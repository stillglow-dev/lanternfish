//! The scopes of the entries of a `uv.lock` or `poetry.lock`: for what each
//! version of a package is installed.
//!
//! A search goes from what the project asks for in one scope to all that comes
//! along, and keeps for each entry the environments ([`crate::python_env`])
//! where it is there. An entry has a row for every scope that has it. A marker
//! that is not known leaves an entry in, never out.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::hash::Hash;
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
/// Most steps for each entry and need of a lockfile with groups, beside those that
/// a small one may take, to choose its versions again.
const AGAIN_STEPS: usize = 8;

/// A package that another one needs, and of its entries in the lockfile those
/// that can be meant.
#[derive(Debug, Clone, Default, PartialEq)]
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
    /// Poetry: the URL, the repository or the path that it names.
    pub(crate) place: Option<String>,
    /// Poetry: the extras of the package that its marker names. Without any of them
    /// it is not needed. In order.
    pub(crate) of_extras: Vec<String>,
}

impl Need {
    /// Whether its marker leaves it to the extra `extra` of the package.
    fn is_of(&self, extra: &str) -> bool {
        let at = self.of_extras.binary_search_by(|e| e.as_str().cmp(extra));
        self.of_extras.is_empty() || at.is_ok()
    }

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
#[derive(Debug, Clone, Default, PartialEq)]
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
    /// Poetry: the other extras of the package that each extra names.
    pub(crate) own: HashMap<String, Vec<String>>,
    pub(crate) groups: Groups,
    /// Poetry: the versions of Python that it is for, as a condition.
    pub(crate) python: usize,
    /// Poetry: only an extra of the project needs it.
    pub(crate) extra: bool,
    /// Poetry: the URL, the repository or the path that it is from, when that is
    /// not an index.
    pub(crate) place: Option<String>,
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
    /// Poetry: a table of its own asks for it. Without one Poetry 1 does not
    /// read the project.
    pub(crate) poetry: bool,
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
    /// So it is since the limit of steps for choosing the versions again was
    /// reached.
    PastLimit,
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

impl Use {
    /// What a version is there for that has two entries, by what each is.
    fn and(self, other: Use) -> Use {
        match (self, other) {
            (Use::In(mut all), Use::In(more)) => {
                for (scope, how) in more {
                    add(&mut all, scope, how);
                }
                one_row_at_run_time(&mut all);
                Use::In(all)
            }
            (found @ Use::In(_), _) | (_, found @ Use::In(_)) => found,
            (nowhere, _) => nowhere,
        }
    }
}

impl Use {
    /// What an entry is there for when versions of Poetry differ: `self` with some
    /// of them and `other` with the rest.
    pub(crate) fn or_by(self, other: Use) -> Use {
        let (mut one, mut two) = match (self, other) {
            (Use::In(one), Use::In(two)) => (one, two),
            (Use::In(only), _) | (_, Use::In(only)) => (only, Scopes::new()),
            (nowhere, _) => return nowhere,
        };
        // What the project asks for itself is there at run time.
        if one.contains_key(&Scope::Compile) || two.contains_key(&Scope::Compile) {
            for of in [&mut one, &mut two] {
                if let Some(how) = of.remove(&Scope::Runtime) {
                    of.insert(Scope::Compile, how);
                }
            }
        }
        let scopes: BTreeSet<Scope> = one.keys().chain(two.keys()).copied().collect();
        let how = |scope: Scope| match (one.get(&scope), two.get(&scope)) {
            (Some(one), Some(two)) if one == two => *one,
            (Some(Certainty::PastLimit), _) | (_, Some(Certainty::PastLimit)) => {
                Certainty::PastLimit
            }
            (Some(Certainty::Open), None | Some(Certainty::Certain))
            | (None | Some(Certainty::Certain), Some(Certainty::Open)) => Certainty::Open,
            _ => Certainty::ByTool,
        };
        Use::In(scopes.into_iter().map(|s| (s, how(s))).collect())
    }
}

/// Of the entries `all` of one package give those that are the same for `same`
/// one answer: what installs the version installs it whichever of them it takes.
pub(crate) fn agree<K: Eq + Hash>(all: &[usize], used: &mut [Use], same: impl Fn(usize) -> K) {
    let mut of: HashMap<K, Use> = HashMap::new();
    for &i in all {
        let one = used[i].clone();
        let one = match of.remove(&same(i)) {
            Some(had) => had.and(one),
            None => one,
        };
        of.insert(same(i), one);
    }
    for &i in all {
        if let Some(one) = of.get(&same(i)) {
            used[i] = one.clone();
        }
    }
}

/// One row for what the project needs itself.
fn one_row_at_run_time(scopes: &mut Scopes) {
    if scopes.contains_key(&Scope::Compile) {
        scopes.remove(&Scope::Runtime);
    }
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
    asked: HashMap<&'p str, Vec<Ask<'p>>>,
    /// Where it is not known whether something is there that has a say in which
    /// of several entries is.
    doubt: Option<Set>,
    /// What needs a package without naming a place that the lockfile has from one
    /// too, and where it may.
    plain: Plain<'p>,
}

/// With the place of a requirement among those of the project ([`Search::order`]);
/// `None` for a package.
type Plain<'p> = HashMap<&'p str, BTreeMap<Option<usize>, Set>>;

/// What asks for one of several entries of a package.
#[derive(Debug)]
struct Ask<'p> {
    need: &'p Need,
    /// Where it is certain that it asks.
    there: Set,
    /// A package asks, and not the project, a group or an extra.
    late: bool,
}

impl Reached<'_> {
    fn has(&self, i: usize) -> bool {
        self.at.get(i).is_some_and(Option::is_some)
    }

    fn set(&self, i: usize) -> Option<&Set> {
        self.at.get(i)?.as_ref()
    }
}

/// Where a search came to, and what it has to look at yet, by node.
#[derive(Default)]
struct Front {
    at: Vec<Option<Set>>,
    todo: Vec<Option<Set>>,
    queue: VecDeque<usize>,
}

impl Front {
    /// The node `n` in the environments `there`.
    fn add(&mut self, n: usize, there: &Set) {
        if self.at.len() <= n {
            self.at.resize(n + 1, None);
            self.todo.resize(n + 1, None);
        }
        let new = match &self.at[n] {
            Some(had) => there.without(had),
            None => there.clone(),
        };
        if new.is_empty() {
            return;
        }
        if self.todo[n].is_none() {
            self.queue.push_back(n);
        }
        for all in [&mut self.at[n], &mut self.todo[n]] {
            *all = Some(all.as_ref().map_or_else(|| new.clone(), |s| s.or(&new)));
        }
    }

    fn next(&mut self) -> Option<(usize, Set)> {
        let n = self.queue.pop_front()?;
        Some((n, self.todo[n].take()?))
    }
}

/// Where a walk over what was found came to, and what it has to look at yet.
struct Walk<'f> {
    found: &'f [Option<Set>],
    at: Vec<Option<Set>>,
    todo: Vec<Option<Set>>,
    queue: VecDeque<usize>,
}

impl<'f> Walk<'f> {
    fn new(found: &'f [Option<Set>]) -> Self {
        Walk {
            found,
            at: vec![None; found.len()],
            todo: vec![None; found.len()],
            queue: VecDeque::new(),
        }
    }

    /// The node `n` in those of the environments `from` where it was found.
    fn add(&mut self, n: usize, from: &Set) {
        let Some(Some(there)) = self.found.get(n) else {
            return;
        };
        let mut new = from.and(there);
        if let Some(had) = &self.at[n] {
            new = new.without(had);
        }
        if new.is_empty() {
            return;
        }
        if self.todo[n].is_none() {
            self.queue.push_back(n);
        }
        for all in [&mut self.at[n], &mut self.todo[n]] {
            *all = Some(all.as_ref().map_or_else(|| new.clone(), |s| s.or(&new)));
        }
    }

    fn next(&mut self) -> Option<(usize, Set)> {
        let n = self.queue.pop_front()?;
        Some((n, self.todo[n].take()?))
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
    /// Of an entry that something is needed of with an extra: the places of the
    /// optional ones among what it needs, by name.
    optional: HashMap<usize, HashMap<&'p str, Vec<usize>>>,
    /// The entries that a need can mean, by its address.
    meant: HashMap<*const Need, Rc<[usize]>>,
    /// Those that none of several entries fits.
    unfit: HashSet<*const Need>,
    /// The names of what does not take each of several entries, or brings
    /// something along that does not.
    choosy: HashSet<&'p str>,
    /// The names of packages with several entries, one of which has a place, and
    /// of what the project asks for these how much it counts for Poetry 1.4: the
    /// last one that has no marker, and more than these one that has.
    placed: HashSet<&'p str>,
    order: HashMap<*const Need, usize>,
    asked: Vec<&'p Need>,
    /// Where anything names the place of each entry, when a package has one.
    named: Vec<Set>,
    /// Where another entry than the one that is named may be there: of [`Choice`].
    stray: HashMap<&'p str, Set>,
    /// Steps that are left for a search and for all of them, and whether there
    /// were too few.
    budget: usize,
    total: usize,
    cut: bool,
    /// An extra brings the extras of its own package that it names.
    own: bool,
    /// Only what needs one of these names is followed: [`Self::to_several`].
    only: Option<HashSet<&'p str>>,
    /// How often each package is needed with some extras, by [`extras_of`].
    with_extras: HashMap<(&'p str, BTreeSet<&'p str>), usize>,
}

/// The name of what `need` needs, and with which extras.
fn extras_of(need: &Need) -> (&str, BTreeSet<&str>) {
    (&need.name, need.extras.iter().map(String::as_str).collect())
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
            // What names a place takes the entry from there. When there is none, it
            // is written in another way, and may be any that is not of an index.
            let has = |is: &dyn Fn(&Entry) -> bool| all.iter().any(|i| is(&self.pkgs[*i]));
            let same = |p: &Entry| p.place == need.place;
            let (named, known) = (need.place.is_some(), has(&same));
            let placed = has(&|p| p.place.is_some());
            let of_place = |p: &Entry| match (named, known) {
                (true, true) => same(p),
                (true, false) => p.place.is_some() || !placed,
                (false, _) => true,
            };
            let fits = |p: &Entry| of_place(p) && need.may_be(p);
            fit.extend(all.iter().filter(|i| fits(&self.pkgs[**i])));
        }
        let none = fit.is_empty();
        let fit: Rc<[usize]> = if none { all.into() } else { fit.into() };
        if none && all.len() > 1 {
            self.unfit.insert(need);
        }
        self.meant.insert(need, fit.clone());
        fit
    }

    /// The node of the entry `i` with `extra`.
    fn node(&mut self, i: usize, extra: &'p str) -> usize {
        let next = self.nodes.len();
        let n = *self.with_extra.entry((i, extra)).or_insert(next);
        if n == next {
            self.nodes.push((i, Some(extra)));
        }
        n
    }

    /// The nodes of the extras that the one of the node `n` names. Poetry does
    /// not look at the marker that it names them under.
    fn own_extras(&mut self, n: usize) -> Vec<usize> {
        let (i, extra) = self.nodes[n];
        let pkgs = self.pkgs;
        let own = extra.filter(|_| self.own).and_then(|e| pkgs[i].own.get(e));
        let own = own.into_iter().flatten();
        own.map(|e| self.node(i, e)).collect()
    }

    /// Whether something else needs a package with the extras that `need` has.
    fn needed_so(&self, need: &Need) -> bool {
        self.with_extras
            .get(&extras_of(need))
            .is_some_and(|n| *n > 1)
    }

    /// Whether something is needed with an extra that names others of its package.
    fn names_own_extras(&self, starts: &[Start<'p>]) -> bool {
        let first = starts.iter().flat_map(|s| s.needs.iter().copied());
        let all = first.chain(self.pkgs.iter().flat_map(|p| &p.deps));
        let mut with = all.filter(|n| !n.extras.is_empty());
        with.any(|n| {
            let own = |i: &usize| n.extras.iter().any(|e| self.pkgs[*i].own.contains_key(e));
            self.entries(&n.name).iter().any(own)
        })
    }

    /// Whether a marker is met with two extras at a time alone, which an older
    /// Poetry does not know ([`of_poetry`]).
    fn needs_two_extras(&mut self, starts: &[Start<'p>]) -> bool {
        let first = starts.iter().flat_map(|s| s.needs.iter().copied());
        let all = first.chain(self.pkgs.iter().flat_map(|p| &p.deps));
        let when: BTreeSet<usize> = all.map(|n| n.when).collect();
        let mut when = when.into_iter();
        when.any(|when| {
            self.envs.extras_of(when).len() > 1 && {
                let [one, two] = [false, true].map(|s| self.envs.met(when, &of_poetry(s)));
                one.may != two.may || one.sure != two.sure
            }
        })
    }

    /// What the node `n` needs.
    fn needs(&mut self, n: usize) -> Vec<&'p Need> {
        let (i, extra) = self.nodes[n];
        let p = &self.pkgs[i];
        let Some(extra) = extra else {
            return p.deps.iter().filter(|d| !d.optional).collect();
        };
        let mut all: Vec<&Need> = Vec::new();
        for (e, needs) in &p.optional {
            all.extend(needs.iter().filter(|_| e == extra));
        }
        let Some(extras) = &p.extras else {
            all.extend(p.deps.iter().filter(|d| d.optional && d.is_of(extra)));
            return all;
        };
        // A package can have very many extras: its needs are looked at once.
        let by_name = self.optional.entry(i).or_insert_with(|| {
            let mut by_name: HashMap<&str, Vec<usize>> = HashMap::new();
            step(p.deps.len());
            for (k, d) in p.deps.iter().enumerate().filter(|(_, d)| d.optional) {
                by_name.entry(&d.name).or_default().push(k);
            }
            by_name
        });
        let names = extras.get(extra).into_iter().flatten();
        let of = names.filter_map(|name| by_name.get(name.as_str()));
        let of: BTreeSet<usize> = of.flatten().copied().collect();
        let listed = of.len();
        let of = of.into_iter().map(|k| &p.deps[k]);
        all.extend(of.filter(|d| d.is_of(extra)));
        // The others were looked at too.
        self.spend(listed.saturating_sub(all.len()));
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
        let mut front = Front::default();
        // `None` for the project.
        let mut from: Option<(usize, Set)> = None;
        loop {
            let late = from.is_some();
            let (needs, delta) = match from {
                None => (first.to_vec(), self.envs.all()),
                Some((n, delta)) => {
                    let own = self.own_extras(n);
                    if !self.spend(own.len()) {
                        break;
                    }
                    own.into_iter().for_each(|n| front.add(n, &delta));
                    (self.needs(n), delta)
                }
            };
            for need in needs {
                let only = self.only.as_ref();
                if only.is_some_and(|o| !o.contains(need.name.as_str())) {
                    step(1);
                    continue;
                }
                let meant = self.meant(need);
                let cost = self.envs.cost(need.when, extras);
                if !self.spend(1 + meant.len() + cost) {
                    out.at = front.at;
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
                if need.place.is_some() && all > 1 {
                    // Several entries have the place that is named, or none has:
                    // Poetry gets it from there then, or it is written in another way.
                    let same = |i: &usize| self.pkgs[*i].place == need.place;
                    if !matches!(&meant[..], [i] if same(i)) {
                        let doubt = out.doubt.get_or_insert_with(|| self.envs.none());
                        *doubt = doubt.or(&there);
                    }
                }
                if all > 1 {
                    let asked = out.asked.entry(&need.name).or_default();
                    asked.push(Ask {
                        need,
                        there: delta.and(&met.sure),
                        late,
                    });
                    if need.place.is_none() && self.placed.contains(need.name.as_str()) {
                        let order = self.order.get(&std::ptr::from_ref(need)).copied();
                        let all = out.plain.entry(&need.name).or_default();
                        let had = all.entry(order).or_insert_with(|| self.envs.none());
                        *had = had.or(&there);
                    }
                }
                let stray = need.place.as_ref();
                let stray = stray.and_then(|_| self.stray.get(need.name.as_str()));
                let stray = stray.map(|s| s.and(&there)).filter(|s| !s.is_empty());
                let entries = match stray {
                    Some(_) => self.entries(&need.name),
                    None => &meant[..],
                };
                for &i in entries {
                    let there = match stray.as_ref() {
                        Some(stray) if meant.binary_search(&i).is_err() => stray,
                        _ => &there,
                    };
                    let there = match allowed {
                        Some(allowed) => there.and(&allowed[i]),
                        None => there.clone(),
                    };
                    if there.is_empty() {
                        continue;
                    }
                    if !self.root[i] || self.through {
                        front.add(i, &there);
                    }
                    for extra in &need.extras {
                        let n = self.node(i, extra);
                        front.add(n, &there);
                    }
                }
            }
            from = front.next();
            if from.is_none() {
                break;
            }
        }
        out.at = front.at;
        out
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

    /// The names with several entries, and those of what leads to one: nothing
    /// else has a say in which of them is there.
    fn to_several(&self) -> HashSet<&'p str> {
        let pkgs = self.pkgs;
        let mut asked_by: HashMap<&str, Vec<&'p str>> = HashMap::new();
        for p in pkgs {
            step(1 + p.deps.len());
            for need in &p.deps {
                asked_by.entry(&need.name).or_default().push(&p.name);
            }
        }
        let several = pkgs.iter().map(|p| p.name.as_str());
        let mut queue: Vec<&str> = several.filter(|n| self.entries(n).len() > 1).collect();
        let mut all = HashSet::new();
        while let Some(name) = queue.pop() {
            if all.insert(name) {
                queue.extend(asked_by.remove(name).into_iter().flatten());
            }
        }
        all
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

    /// Of `found`, where Poetry 2 comes to each entry that the names in `first`
    /// lead to: from what is there by the names of what that needs there. With
    /// `sure` a marker that is not known is not met. Whether there was one is
    /// said too.
    fn followed(
        &mut self,
        first: &[&'p Need],
        extras: &Extras<'_>,
        found: &[Option<Set>],
        sure: bool,
    ) -> (Vec<Option<Set>>, bool) {
        let mut walk = Walk::new(found);
        let all = self.envs.all();
        for i in first.iter().flat_map(|n| self.entries(&n.name)) {
            walk.add(*i, &all);
        }
        // The extras that each entry is needed with.
        let mut with: HashMap<usize, Vec<usize>> = HashMap::new();
        for (n, (i, extra)) in self.nodes.iter().enumerate().take(found.len()) {
            if extra.is_some() && found[n].is_some() {
                with.entry(*i).or_default().push(n);
            }
        }
        let mut unknown = false;
        self.budget = self.size * 64 + (1 << 14);
        while let Some((i, new)) = walk.next() {
            for &n in std::iter::once(&i).chain(with.get(&i).into_iter().flatten()) {
                let Some(Some(here)) = found.get(n) else {
                    continue;
                };
                let here = here.and(&new);
                for need in self.needs(n) {
                    let entries = self.entries(&need.name);
                    let cost = self.envs.cost(need.when, extras);
                    if !self.spend(1 + entries.len() + cost) {
                        return (walk.at, unknown);
                    }
                    let met = self.envs.met(need.when, extras);
                    unknown |= met.may != met.sure;
                    let there = here.and(if sure { &met.sure } else { &met.may });
                    entries.iter().for_each(|i| walk.add(*i, &there));
                }
            }
        }
        (walk.at, unknown)
    }

    /// Of `found`, where each entry counts as one that is not optional, since
    /// `first` names it or what needs it there. A marker of these is not asked:
    /// something else has the entry where it is not met. With `sure` a marker
    /// that is not known is not met.
    fn not_optional(
        &mut self,
        first: &[&'p Need],
        extras: &Extras<'_>,
        found: &[Option<Set>],
        sure: bool,
    ) -> Vec<Option<Set>> {
        let mut walk = Walk::new(found);
        let all = self.envs.all();
        // With extras it is another package for Poetry, and only what needs it with
        // the same ones has that.
        for need in first {
            if !need.extras.is_empty() && (sure || !self.needed_so(need)) {
                continue;
            }
            let fits = |i: &&usize| need.may_be(&self.pkgs[**i]);
            for &i in self.entries(&need.name).iter().filter(fits) {
                walk.add(i, &all);
                for e in &need.extras {
                    if let Some(n) = self.with_extra.get(&(i, e.as_str())) {
                        walk.add(*n, &all);
                    }
                }
            }
        }
        self.budget = self.size * 64 + (1 << 14);
        while let Some((n, new)) = walk.next() {
            let own = self.own_extras(n);
            if !self.spend(own.len()) {
                return walk.at;
            }
            own.into_iter().for_each(|n| walk.add(n, &new));
            for need in self.needs(n) {
                let meant = self.meant(need);
                let cost = self.envs.cost(need.when, extras);
                if !self.spend(1 + meant.len() * (1 + need.extras.len()) + cost) {
                    return walk.at;
                }
                let met = self.envs.met(need.when, extras);
                let there = new.and(if sure { &met.sure } else { &met.may });
                for &i in meant.iter() {
                    walk.add(i, &there);
                    for e in &need.extras {
                        if let Some(n) = self.with_extra.get(&(i, e.as_str())) {
                            walk.add(*n, &there);
                        }
                    }
                }
            }
        }
        walk.at
    }

    /// How certain it is that each entry is there since `named` names it or what
    /// needs it, though the markers on the way from these do not lead to it. For
    /// lockfiles with one entry for each package. `ways` has all that is there
    /// with each version of Poetry that reads the project, and `run` is there for
    /// the project itself; `None` for what none of them installs.
    fn named_again(
        &mut self,
        named: &[&'p Need],
        extras: &Extras<'_>,
        ways: &[Vec<&'p Need>],
        run: &[Option<Set>],
    ) -> Vec<Option<Certainty>> {
        let mut all: Vec<[Vec<Option<Set>>; 2]> = Vec::with_capacity(ways.len());
        for with in ways {
            let found = self.reach(with, extras, None).at;
            let may = self.not_optional(named, extras, &found, false);
            let sure = self.not_optional(named, extras, &found, true);
            all.push([may, sure]);
        }
        let at = |of: &[Option<Set>], i: usize| {
            let both = [of, run].map(|of| of.get(i).and_then(Option::as_ref));
            let both = both.into_iter().flatten().cloned();
            both.reduce(|a, b| a.or(&b))
        };
        // For each version whether it installs the entry, and that is certain.
        let how = |i: usize| {
            let one = |[may, sure]: &[Vec<Option<Set>>; 2]| {
                let sure = at(sure, i).map(|s| how_in(&self.envs, &s));
                at(may, i).map(|_| sure == Some(Certainty::Certain))
            };
            let each: Vec<Option<bool>> = all.iter().map(one).collect();
            if each.iter().all(Option::is_none) {
                None
            } else if self.cut || each.contains(&Some(false)) {
                Some(Certainty::Open)
            } else if each.contains(&None) {
                Some(Certainty::ByTool)
            } else {
                Some(Certainty::Certain)
            }
        };
        (0..self.pkgs.len()).map(how).collect()
    }

    /// Which of several versions Poetry installs with `first` where its
    /// lockfile does not say. What has to be there refuses some; of the others
    /// it takes the highest, unless one of those refuses another one. Which it
    /// takes then depends on the order in which it looks at them.
    fn chosen(&mut self, first: &[&'p Need], extras: &Extras<'_>) -> Choice<'p> {
        let of: Vec<usize> = self.pkgs.iter().map(|p| p.python).collect();
        let mut left: Vec<Set> = of
            .into_iter()
            .map(|python| self.envs.met(python, extras).may.clone())
            .collect();
        self.leave_out_second(&mut left, extras);
        let several = self.by_name.iter().filter(|(_, all)| all.len() > 1);
        let mut several: Vec<(&str, &'p [usize])> =
            several.map(|(name, all)| (*name, all.as_slice())).collect();
        several.sort_unstable();
        // Where something needs a package without naming a place. It takes the
        // highest version wherever that is from, the first entry of two that are
        // equal, unless the project, a group or an extra names a place.
        let plain = match self.placed.is_empty() {
            true => HashMap::new(),
            false => self.reach(first, extras, Some(&left)).plain,
        };
        let mut firm = Vec::new();
        let mut alone: Vec<Set> = Vec::new();
        // What is there whatever is not known.
        let mut known: Option<Vec<Option<Set>>> = None;
        let mut doubt = self.envs.none();
        let mut unsure = self.envs.none();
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
            let Some(refused) = self.refused(&found, &plain) else {
                return self.open();
            };
            let mut changed = false;
            for (i, refused) in refused {
                changed |= !left[i].and(&refused).is_empty();
                left[i] = left[i].without(&refused);
            }
            match self.leave_out_unmet(&several, &mut left, &mut unsure, extras) {
                Some(more) => changed |= more,
                None => return self.open(),
            }
            doubt = found.doubt.map_or(doubt.clone(), |d| d.or(&doubt));
            doubt = doubt.or(&unsure);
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
        let mut open = unsure;
        let mut stray;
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
            let Some(refused) = self.refused(&found, &plain) else {
                return self.open();
            };
            match self.by_order(&found, &plain, &highest) {
                Some(all) => stray = all,
                None => return self.open(),
            }
            open = stray.values().fold(open, |open, s| open.or(s));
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
            for Ask { need, there, .. } in asked {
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
            stray,
        }
    }

    /// Of two entries of one version from different places the first one is there,
    /// but where something names the place of the second one: take that out of
    /// `left` elsewhere.
    fn leave_out_second(&mut self, left: &mut [Set], extras: &Extras<'_>) {
        if self.placed.is_empty() {
            return;
        }
        if self.named.is_empty() {
            let mut named = vec![self.envs.none(); self.pkgs.len()];
            let of_packages = self.pkgs.iter().flat_map(|p| &p.deps);
            let all = self.asked.iter().copied().chain(of_packages);
            let all: Vec<&Need> = all.filter(|n| n.place.is_some()).collect();
            for need in all {
                let there = self.envs.met(need.when, extras).may.clone();
                for i in self.meant(need).iter() {
                    named[*i] = named[*i].or(&there);
                }
            }
            self.named = named;
        }
        for name in &self.placed {
            // Where an entry before it has the version.
            let mut before: HashMap<Option<&str>, Set> = HashMap::new();
            for &i in &self.by_name[name] {
                let version = self.pkgs[i].version.as_deref();
                let had = before.entry(version).or_insert_with(|| self.envs.none());
                let own = left[i].clone();
                left[i] = own.without(&had.without(&self.named[i]));
                *had = had.or(&own);
            }
        }
    }

    /// Of several entries of a name, one that needs what none of the entries in
    /// `left` is cannot be there: take it out of `left`, and say whether there
    /// was any. `None` when no steps are left. Where it names a place versions of
    /// Poetry can have it beside another entry: that is `unsure`.
    fn leave_out_unmet(
        &mut self,
        several: &[(&str, &'p [usize])],
        left: &mut [Set],
        unsure: &mut Set,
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
                if unmet.is_empty() {
                    continue;
                }
                if need.place.is_some() {
                    *unsure = unsure.or(&unmet);
                } else {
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
    fn open(&self) -> Choice<'p> {
        Choice {
            allowed: vec![self.envs.all(); self.pkgs.len()],
            open: self.envs.all(),
            firm: Vec::new(),
            alone: vec![self.envs.none(); self.pkgs.len()],
            left: vec![self.envs.all(); self.pkgs.len()],
            stray: self.placed.iter().map(|n| (*n, self.envs.all())).collect(),
        }
    }

    /// The entries that something which was found does not take, and where;
    /// `None` when no steps are left. A package that names a place refuses no
    /// other entry where something else needs the package without one, and the
    /// project does not where what asks without one counts more.
    fn refused(&mut self, found: &Reached<'p>, plain: &Plain<'p>) -> Option<Vec<(usize, Set)>> {
        let mut out: HashMap<usize, Set> = HashMap::new();
        for (name, asked) in &found.asked {
            let all = self.entries(name);
            for Ask { need, there, late } in asked {
                let meant = self.meant(need);
                if !self.spend(all.len()) {
                    return None;
                }
                let there = &match need.place.is_some() {
                    true => there.without(&self.not_bound(need, *late, plain)?),
                    false => there.clone(),
                };
                // Both are in order.
                for i in all.iter().filter(|i| meant.binary_search(i).is_err()) {
                    let refused = out.entry(*i).or_insert_with(|| self.envs.none());
                    *refused = refused.or(there);
                }
            }
        }
        (!self.cut).then(|| out.into_iter().collect())
    }

    /// Of what is `plain`, where it need not get the entry from the place that
    /// `need` names: for Poetry 1.4 that goes by [`Self::order`].
    /// `None` when no steps are left.
    fn not_bound(&mut self, need: &Need, late: bool, plain: &Plain<'p>) -> Option<Set> {
        let at = self.order.get(&std::ptr::from_ref(need)).copied();
        let mut free = self.envs.none();
        for (order, there) in plain.get(need.name.as_str()).into_iter().flatten() {
            if !self.spend(1) {
                return None;
            }
            if late || *order > at {
                free = free.or(there);
            }
        }
        Some(free)
    }

    /// By name, where the version of Poetry, and the order in which it looks at
    /// the packages, decides between entries: something names a place, and what
    /// need not go by it ([`Self::refused`]) gets another one as the `highest`.
    /// `None` when no steps are left.
    fn by_order(
        &mut self,
        found: &Reached<'p>,
        plain: &Plain<'p>,
        highest: &[Set],
    ) -> Option<HashMap<&'p str, Set>> {
        let mut out: HashMap<&str, Set> = HashMap::new();
        for name in &self.placed.clone() {
            let all = self.entries(name);
            let asked = found.asked.get(name).into_iter().flatten();
            for Ask { need, there, late } in asked.filter(|a| a.need.place.is_some()) {
                let meant = self.meant(need);
                if !self.spend(all.len()) {
                    return None;
                }
                let mut open = self.envs.none();
                let plain = there.and(&self.not_bound(need, *late, plain)?);
                for i in all.iter().filter(|i| meant.binary_search(i).is_err()) {
                    open = open.or(&plain.and(&highest[*i]));
                }
                if !open.is_empty() {
                    let had = out.entry(name).or_insert_with(|| self.envs.none());
                    *had = had.or(&open);
                }
            }
        }
        Some(out)
    }

    /// [`Self::reach`] for what was chosen.
    fn reach_chosen(
        &mut self,
        first: &[&'p Need],
        extras: &Extras<'_>,
        allowed: &[Set],
        choice: &Choice<'p>,
    ) -> Reached<'p> {
        self.stray.clone_from(&choice.stray);
        let found = self.reach(first, extras, Some(allowed));
        self.stray.clear();
        found
    }
}

/// Which of several versions are there.
struct Choice<'p> {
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
    /// By name, where what names a place may get another entry.
    stray: HashMap<&'p str, Set>,
}

impl Choice<'_> {
    /// Of the environments `at` where the entry `i` was found, those where it is
    /// for certain. `firm` is what comes along whichever versions are chosen.
    fn sure(&self, i: usize, at: &Set, firm: &Reached<'_>) -> Set {
        let mut sure = at.without(&self.open);
        let known = self.firm.get(i).and_then(Option::as_ref);
        if let (Some(known), Some(firm)) = (known, firm.set(i)) {
            sure = sure.or(&known.and(at).and(firm));
        }
        sure
    }

    /// Whether it is there for certain in one of them.
    fn is_certain(&self, envs: &Envs, i: usize, at: &Set, firm: &Reached<'_>) -> bool {
        let sure = self.sure(i, at, firm);
        !sure.is_empty() && envs.told_in(&sure) == Told::Always
    }
}

/// The extras as Poetry reads them in the needs of a package: an extra that is
/// asked for turns a need on by its name, and the marker says no more of it. That
/// of the project (`extra == 'cpu' and extra != 'cuda'`) is met with some extras.
/// With `several` that can be more than one, as from Poetry 2 on.
pub(crate) fn of_poetry<'t>(several: bool) -> Extras<'t> {
    Extras {
        id: usize::MAX - 1 - usize::from(several),
        on: Vec::new(),
        off: Rc::default(),
        rest: Some(true),
        either: true,
        one: !several,
    }
}

/// What each of `pkgs` is there for, and whether a search was cut short; `envs` is
/// given back.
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
) -> (Vec<Use>, bool, Envs) {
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
        optional: HashMap::new(),
        meant: HashMap::new(),
        unfit: HashSet::new(),
        choosy: HashSet::new(),
        placed: HashSet::new(),
        order: HashMap::new(),
        asked: Vec::new(),
        named: Vec::new(),
        stray: HashMap::new(),
        budget: 0,
        total: size * 512 + (1 << 20),
        cut: false,
        own: false,
        only: None,
        with_extras: HashMap::new(),
    };
    if poetry {
        let several = pkgs.iter().filter(|p| p.place.is_some());
        let several = several.map(|p| p.name.as_str());
        search.placed = several.filter(|n| by_name[n].len() > 1).collect();
        let asked = starts.iter().flat_map(|s| s.needs.iter().copied());
        let asked = asked.filter(|n| search.placed.contains(n.name.as_str()));
        search.asked = asked.collect();
        let asked = search.asked.iter().enumerate();
        // For Poetry 1.4 one with a marker counts more than any without, and one
        // that names no place more than one that does.
        let of = |(k, n): (usize, &&Need)| match (search.envs.is_always(n.when), &n.place) {
            (true, _) => k,
            (false, Some(_)) => search.asked.len(),
            (false, None) => search.asked.len() + 1 + k,
        };
        let all = asked.map(|(k, n)| (std::ptr::from_ref(*n), of((k, n))));
        search.order = all.collect();
        let first = starts.iter().flat_map(|s| s.needs.iter().copied());
        let all = first.chain(pkgs.iter().flat_map(|p| &p.deps));
        for need in all.filter(|n| !n.extras.is_empty()) {
            step(1 + need.extras.len());
            *search.with_extras.entry(extras_of(need)).or_default() += 1;
        }
    }
    let mut out = uses_in(&mut search, starts, conflicts, poetry);
    // Poetry from 2.1 on follows the extras of its own package that an extra
    // names, and a marker can have two extras. An older one does neither. What only
    // one of them does is not certain.
    if poetry && (search.names_own_extras(starts) || search.needs_two_extras(starts)) {
        search.own = true;
        search.total = size * 512 + (1 << 20);
        let new = uses_in(&mut search, starts, conflicts, poetry);
        out = out.into_iter().zip(new).map(|(a, b)| a.or_by(b)).collect();
    }
    (out, search.cut, search.envs)
}

/// [`uses`] for one way to read the extras of a package.
fn uses_in<'p>(
    search: &mut Search<'p>,
    starts: &[Start<'p>],
    conflicts: &[Vec<String>],
    poetry: bool,
) -> Vec<Use> {
    let pkgs = search.pkgs;
    let mut scopes: Vec<Scopes> = vec![Scopes::new(); pkgs.len()];
    let mut never = vec![false; pkgs.len()];
    if poetry {
        search.find_choosy();
        never = uses_of_poetry(search, starts, &mut scopes);
    } else {
        uses_of_uv(search, starts, conflicts, &mut scopes);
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
    scopes.iter_mut().for_each(one_row_at_run_time);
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
    out
}

/// Whether what the lockfile says of the groups of `p` leaves `kind` open.
fn says(p: &Entry, kind: Scope) -> bool {
    let main = matches!(kind, Scope::Runtime | Scope::Optional);
    match &p.groups {
        // The word for what an entry is for does not count for any Poetry, and can be
        // that of a group though the project needs it too.
        Groups::Unsaid | Groups::Category(_) => true,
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
        either: false,
        one: false,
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
    /// All that has a say in the versions, for both or for each of two versions of
    /// Poetry. For a lockfile without groups that is
    /// also what is optional and was not asked for, but for a marker that names
    /// an extra: Poetry 2 looks at it and Poetry 1 does not. An entry is there
    /// for certain when it is for both.
    with: Vec<Vec<&'p Need>>,
    /// Whether an entry that is there in this way is there for its scope.
    /// Otherwise it may be, with more than the scope itself.
    decides: bool,
}

/// What a project of Poetry asks for.
#[derive(Clone)]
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
    /// Whether Poetry 1 reads what is optional.
    old: bool,
    /// Whether the lockfile has each extra. No Poetry installs one that only the
    /// manifest has.
    locked: bool,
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
            old: starts
                .iter()
                .all(|s| s.poetry || s.scope != Scope::Optional),
            locked: starts
                .iter()
                .all(|s| s.extras.is_some() || s.scope != Scope::Optional),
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

    /// What is optional and there with a version of Poetry when no extra is asked
    /// for, by version. Poetry 2 leaves out what has the marker of an extra.
    /// Poetry 1 does not, and does not read what `[project]` asks for.
    fn without_extras(&self) -> Vec<Vec<&'p Need>> {
        let mut all = vec![self.plain.clone()];
        if self.old && self.extras_count() {
            all.push(self.optional.clone());
        }
        all
    }

    /// What is asked for in one scope.
    fn of_kind(&self, kind: Scope) -> Vec<&'p Need> {
        match kind {
            Scope::Runtime => self.run.clone(),
            Scope::Optional => self.of_extras(),
            _ => {
                let own = self.groups.iter().filter(|(k, _)| *k == kind);
                all_of(&own.map(|(_, n)| n.as_slice()).collect::<Vec<_>>())
            }
        }
    }

    /// What all extras have.
    fn of_extras(&self) -> Vec<&'p Need> {
        all_of(&self.extras.iter().map(Vec::as_slice).collect::<Vec<_>>())
    }

    /// Whether the extras that are asked for have a say in the versions.
    fn extras_count(&self) -> bool {
        self.plain.len() < self.optional.len()
    }

    /// The ways to what is there for `kind`; with `several` also those that
    /// change only which version is.
    fn ways(&self, kind: Scope, several: bool) -> Vec<Way<'p>> {
        // For both versions of Poetry, the first one first.
        let both = |needs: &[&'p Need]| {
            let mut all = Vec::new();
            if self.old || !self.extras_count() {
                all.push(all_of(&[&self.run, needs, &self.optional]));
            }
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

/// The names that Poetry 1 comes to from those in `from`: by the names of what
/// the last entry of each needs, whatever its markers, and also where that entry
/// is not there.
fn by_last_entry<'p>(search: &Search<'p>, from: &[&'p Need]) -> HashSet<&'p str> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut queue: Vec<&str> = from.iter().map(|n| n.name.as_str()).collect();
    while let Some(name) = queue.pop() {
        if let (true, Some(last)) = (seen.insert(name), search.entries(name).last()) {
            let deps = &search.pkgs[*last].deps;
            step(1 + deps.len());
            queue.extend(deps.iter().map(|d| d.name.as_str()));
        }
    }
    seen
}

/// How certain it is that each entry is installed with the extras of the project
/// though the markers on the way from them do not lead to it; `None` where it is
/// not. Something optional that the extras do not have can bring it, and then it
/// is installed when Poetry comes to its name from the extras: Poetry 1 by all
/// names (`by_name`), and Poetry 2 by those that are needed where it is. What is
/// `settled` is not asked for.
fn beside_the_way<'p>(
    search: &mut Search<'p>,
    wanted: &Wanted<'p>,
    by_name: &HashSet<&'p str>,
    there: &[Set],
    several: bool,
    settled: impl Fn(usize) -> bool,
    choose: &mut dyn FnMut(&mut Search<'p>, &[&'p Need]) -> Rc<Choice<'p>>,
) -> Vec<Option<Certainty>> {
    let extras = of_poetry(search.own);
    let of_extras = wanted.of_extras();
    let every = all_of(&[&wanted.run, &wanted.optional]);
    // Where each entry may be with what is asked for, and where it is.
    let mut found = |search: &mut Search<'p>, with: &[&'p Need]| {
        if !several {
            let found = search.reach(with, &extras, Some(there)).at;
            return (found.clone(), found);
        }
        let choice = choose(search, with);
        let within = |of: &[Set]| -> Vec<Set> {
            let both = of.iter().zip(there);
            both.map(|(a, b)| a.and(b)).collect()
        };
        let may = search.reach(with, &extras, Some(&within(&choice.allowed)));
        let firm = search.reach(with, &extras, Some(&within(&choice.alone)));
        let mut sure = may.at.clone();
        for (n, at) in sure.iter_mut().enumerate() {
            // With an extra it is there where it is without.
            let i = search.nodes[n].0;
            *at = at.as_ref().map(|at| choice.sure(i, at, &firm));
        }
        (may.at, sure)
    };
    let (may, sure) = found(search, &every);
    let size = search.pkgs.len();
    let at = |all: &[Option<Set>], i: usize| all.get(i).cloned().flatten();
    // What is there without an extra is not there for one.
    let mut left: Vec<usize> = (0..size)
        .filter(|i| !settled(*i) && at(&may, *i).is_some())
        .collect();
    if left.is_empty() {
        return vec![None; size];
    }
    let run = search.reach(&wanted.run, &extras, Some(there)).at;
    let beside = |all: &Option<Set>, run: &[Option<Set>], i: usize| {
        let all = all.as_ref()?;
        let rest = at(run, i).map_or_else(|| all.clone(), |r| all.without(&r));
        (!rest.is_empty()).then_some(rest)
    };
    left.retain(|i| beside(&may[*i], &run, *i).is_some());
    if left.is_empty() {
        return vec![None; size];
    }
    // Poetry 2 leaves out what is of no extra and has the marker of one.
    let asked = all_of(&[&wanted.run, &of_extras, &wanted.plain]);
    let sure_of_new = match asked.len() < every.len() {
        true => found(search, &asked).1,
        false => sure.clone(),
    };
    // Also not what counts as one that is not optional.
    let named = search.not_optional(&wanted.run, &extras, &sure, true);
    let (new_may, unknown) = search.followed(&of_extras, &extras, &may, false);
    let new_sure = match unknown || sure_of_new != may {
        true => search.followed(&of_extras, &extras, &sure_of_new, true).0,
        false => new_may.clone(),
    };
    // Another version of something can be there with some of the extras alone, or
    // with a group.
    let varies = several && (wanted.extras_count() || !wanted.groups.is_empty());
    let new_any = varies.then(|| {
        let any = search.reach(&every, &extras, Some(there)).at;
        search.followed(&of_extras, &extras, &any, false).0
    });
    let mut out = vec![None; size];
    for i in left {
        let alone = |all: &[Option<Set>]| beside(&beside(&at(all, i), &run, i), &named, i);
        let is = |may: Option<Set>, sure: Option<Set>| {
            may.map(|_| sure.map_or(Certainty::Open, |s| how_in(&search.envs, &s)))
        };
        let old = by_name.contains(search.pkgs[i].name.as_str());
        let old = old.then(|| is(alone(&may), alone(&sure))).flatten();
        let new = is(alone(&new_may), alone(&new_sure));
        let open = new_any.as_ref().is_some_and(|any| alone(any).is_some());
        out[i] = match (old, new) {
            (None, None) => None,
            (Some(Certainty::Certain), Some(Certainty::Certain)) => Some(Certainty::Certain),
            (Some(Certainty::Certain), None) if !open && !search.cut => Some(Certainty::ByTool),
            (None, Some(Certainty::Certain)) if !search.cut => Some(Certainty::ByTool),
            _ => Some(Certainty::Open),
        };
    }
    out
}

/// The extras `on` of the project and no other one, as Poetry 2 reads a marker of
/// what the project asks for. `id` tells them from others.
fn with_extras(id: usize, on: Vec<&str>) -> Extras<'_> {
    Extras {
        id: usize::MAX - 3 - id,
        on,
        off: Rc::default(),
        rest: Some(false),
        either: false,
        one: false,
    }
}

/// What is optional and has a marker that no extra which has it meets, and not
/// all of them together: Poetry 2 never installs it, and Poetry 1 does not ask.
fn met_by_no_extra(search: &mut Search<'_>, starts: &[Start<'_>]) -> HashSet<*const Need> {
    let mut names: BTreeMap<&str, usize> = BTreeMap::new();
    for e in starts.iter().flat_map(|s| s.extras.iter().flatten()) {
        let next = names.len();
        names.entry(e).or_insert(next);
    }
    let all = with_extras(names.len() + 1, names.keys().copied().collect());
    let mut out = HashSet::new();
    search.budget = search.size * 64 + (1 << 14);
    for s in starts {
        let of = s.extras.as_deref().unwrap_or_default();
        for need in s.needs.iter().filter(|_| !of.is_empty()) {
            if !search.envs.names_extra(need.when) {
                continue;
            }
            // Each of its extras alone, and then all that there are.
            let alone = of.iter();
            let alone = alone.map(|e| with_extras(names[e.as_str()] + 1, vec![e]));
            let mut met = false;
            for extras in alone.chain([all.clone()]) {
                let cost = search.envs.cost(need.when, &extras);
                if !search.spend(1 + cost) {
                    return out;
                }
                met |= !search.envs.met(need.when, &extras).may.is_empty();
            }
            if !met {
                out.insert(std::ptr::from_ref(*need));
            }
        }
    }
    out
}

/// What a Poetry installs for `kind` that goes by what the packages of a lockfile
/// need, and not by the groups and markers in it, with one entry for each
/// package. Beside how certain it is that `kind` brings an entry stands whether
/// it is certain to be there with it, for the project itself too.
fn chosen_again<'p>(
    search: &mut Search<'p>,
    wanted: &Wanted<'p>,
    kind: Scope,
    by_name: &HashSet<&'p str>,
    choose: &mut dyn FnMut(&mut Search<'p>, &[&'p Need]) -> Rc<Choice<'p>>,
) -> Vec<(Option<Certainty>, bool)> {
    let extras = of_poetry(search.own);
    let from = wanted.of_kind(kind);
    let found = search.reach(&from, &extras, None).at;
    let with_run = all_of(&[&wanted.run, &from]);
    let beside = search.reach(&with_run, &extras, None).at;
    let anyway = match kind {
        Scope::Optional => search.reach(&wanted.run, &extras, None).at,
        _ => Vec::new(),
    };
    let more = match kind {
        Scope::Optional => {
            let all = vec![search.envs.all(); search.pkgs.len()];
            beside_the_way(search, wanted, by_name, &all, false, |_| false, choose)
        }
        _ => search.named_again(&from, &extras, &wanted.without_extras(), &[]),
    };
    let at = |all: &[Option<Set>], i: usize| all.get(i).cloned().flatten();
    let how = |i: usize| {
        let rest = at(&found, i).map(|f| match at(&anyway, i) {
            Some(run) => f.without(&run),
            None => f,
        });
        let direct = rest.filter(|r| !r.is_empty());
        let direct = direct.map(|r| how_in(&search.envs, &r));
        let how = direct.max(more.get(i).copied().flatten());
        let with_run = at(&beside, i).map(|s| how_in(&search.envs, &s));
        (how, how.max(with_run) == Some(Certainty::Certain))
    };
    (0..search.pkgs.len()).map(how).collect()
}

/// What a Poetry takes for a scope that goes by what the packages of a lockfile
/// need, and not by the groups in it.
struct Again {
    /// Of the entries that the groups have for certain, those that it does not take
    /// for certain. It is not said of one that nothing leads to: what needs it is
    /// not known.
    left: Vec<usize>,
    /// By entry, how certain it is that it takes it.
    taken: Vec<Option<Certainty>>,
    /// Whether all ways were looked at.
    all: bool,
}

/// [`Again`] for `kind`, of which the groups have `certain`; it is not asked of an
/// entry that they have in another way (`there`) whether it is taken.
fn taken_again<'p>(
    search: &mut Search<'p>,
    wanted: &Wanted<'p>,
    kind: Scope,
    certain: Vec<usize>,
    there: impl Fn(usize) -> bool,
    chosen: &mut HashMap<Vec<*const Need>, Rc<Choice<'p>>>,
) -> Again {
    let extras = of_poetry(search.own);
    let named = search.wide(&wanted.of_kind(kind));
    let certain: Vec<usize> = certain.into_iter().filter(|i| named[*i]).collect();
    // Those that the groups do not have, and that were not found yet.
    let asked = (0..search.pkgs.len()).filter(|i| named[*i] && !there(*i));
    let mut asked: Vec<usize> = asked.collect();
    // What each of the two versions of Poetry does not take, as [`Way::with`] has them.
    let mut left = [certain.clone(), certain];
    let mut out = Again {
        left: Vec::new(),
        taken: vec![None; search.pkgs.len()],
        all: true,
    };
    // What is said of the project itself and of its extras is without a group.
    let mut wanted = wanted.clone();
    if matches!(kind, Scope::Runtime | Scope::Optional) {
        wanted.groups.clear();
    }
    let ways = wanted.ways(kind, true).into_iter();
    let ways = ways.filter(|w| w.decides || kind == Scope::Optional);
    let least = search
        .total
        .saturating_sub(search.size * AGAIN_STEPS + (1 << 18));
    let ways = ways.flat_map(|w| {
        let several = w.with.len() > 1;
        let with = w.with.into_iter().enumerate();
        with.map(move |(v, with)| (w.from.clone(), several.then_some(v), with))
    });
    for (from, version, with) in ways {
        let settled = asked.is_empty() && left.iter().all(Vec::is_empty);
        if settled || from.is_empty() {
            continue;
        }
        if search.cut || search.total <= least {
            out.all = false;
            break;
        }
        let mut key: Vec<_> = with.iter().map(|n| std::ptr::from_ref(*n)).collect();
        key.sort_unstable();
        let choice = chosen.entry(key).or_insert_with(|| {
            search.only = Some(search.to_several());
            let choice = Rc::new(search.chosen(&with, &extras));
            search.only = None;
            choice
        });
        let found = search.reach(&from, &extras, Some(&choice.allowed));
        // One that may be there is not taken for certain. What comes along whichever
        // versions are chosen is looked for where that has a say.
        let none = Reached::default();
        let is = |search: &Search<'p>, i: usize, at: &Set, firm: &Reached<'p>| {
            choice.is_certain(&search.envs, i, at, firm)
        };
        let open = |i: &usize| found.set(*i).is_some_and(|at| !is(search, *i, at, &none));
        let firm = match left.iter().flatten().chain(&asked).any(open) {
            true => search.reach(&from, &extras, Some(&choice.alone)),
            false => none,
        };
        for (v, left) in left.iter_mut().enumerate() {
            if version.is_none_or(|of| of == v) {
                left.retain(|i| !found.set(*i).is_some_and(|at| is(search, *i, at, &firm)));
            }
        }
        // What is there without an extra is not there for one.
        let anyway = match kind == Scope::Optional && asked.iter().any(|i| found.has(*i)) {
            true => search.reach(&wanted.run, &extras, Some(&choice.allowed)),
            false => Reached::default(),
        };
        asked.retain(|&i| {
            let at = found.set(i).map(|at| match anyway.set(i) {
                Some(run) => at.without(run),
                None => at.clone(),
            });
            let Some(at) = at.filter(|at| !at.is_empty()) else {
                return true;
            };
            let certain = is(search, i, &at, &firm);
            out.taken[i] = Some(match certain {
                true => Certainty::Certain,
                false => Certainty::Open,
            });
            !certain
        });
    }
    let either: BTreeSet<usize> = left.into_iter().flatten().collect();
    out.left = either.into_iter().collect();
    out.all &= !search.cut;
    out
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
    let extras = of_poetry(search.own);
    // The extras of the project itself, in the marker of an entry.
    let own = |id: usize, rest: Option<bool>| Extras {
        id,
        on: Vec::new(),
        off: Rc::default(),
        rest,
        either: false,
        one: false,
    };
    let (without, with) = (own(0, Some(false)), own(1, None));
    // Where the lockfile has an entry for a scope.
    let allowed = |search: &mut Search<'p>, kind: Scope| -> Vec<Set> {
        let mut all = Vec::with_capacity(pkgs.len());
        for p in pkgs {
            all.push(match &p.groups {
                // The word is that of a Poetry that does not follow these extras.
                Groups::Category(_) if search.own => search.envs.all(),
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
    let by_name = by_last_entry(search, &wanted.of_extras());
    let one_each = search.by_name.values().all(|all| all.len() == 1);
    let mut chosen: HashMap<Vec<*const Need>, Rc<Choice<'p>>> = HashMap::new();
    let mut again_chosen = HashMap::new();
    let mut choose = |search: &mut Search<'p>, with: &[&'p Need]| -> Rc<Choice<'p>> {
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
    let unmet = met_by_no_extra(search, starts);
    let mut never = vec![false; pkgs.len()];
    let mut more: Vec<Scopes> = vec![Scopes::new(); pkgs.len()];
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
                let found = search.reach_chosen(&way.from, &extras, &both, &choice);
                let alone = within(&choice.alone, &there);
                let firm = search.reach(&way.from, &extras, Some(&alone));
                all.push((found, choice, firm));
            }
            for (i, here) in here.iter_mut().enumerate() {
                let is = |(found, choice, firm): &(Reached<'p>, Rc<Choice<'p>>, Reached<'p>)| {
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
            for (s, here) in scopes.iter_mut().zip(here) {
                if let Some(how) = here {
                    add(s, kind, how);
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
                let choice = choose(search, &from);
                let left = within(&choice.left, &there);
                let found = search.reach_chosen(&from, &extras, &left, &choice);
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
            let own = wanted.of_kind(kind);
            let there = match several {
                true => {
                    let with = all_of(&[&wanted.run, &own, &wanted.optional]);
                    within(&choose(search, &with).allowed, &there)
                }
                false => there.clone(),
            };
            let found = search.reach(&wanted.optional, &extras, Some(&there));
            let named = search.named(&own, &found);
            let certain = |s: &Scopes| s.get(&kind) == Some(&Certainty::Certain);
            let open = |(s, named): (&Scopes, &bool)| *named && !certain(s);
            let known = match !several && scopes.iter().zip(&named).any(open) {
                true => {
                    let ways = wanted.without_extras();
                    let ways = ways.iter().map(|w| all_of(&[&wanted.run, w]));
                    let ways: Vec<_> = ways.collect();
                    search.named_again(&own, &extras, &ways, &[])
                }
                false => Vec::new(),
            };
            for (i, s) in scopes.iter_mut().enumerate().filter(|(i, _)| named[*i]) {
                match known.get(i) {
                    Some(how) => how.iter().for_each(|how| add(s, kind, *how)),
                    None => add(s, kind, Certainty::Open),
                }
            }
        }
        if kind == Scope::Optional && !pkgs.iter().any(said) {
            let settled = |i: usize| {
                let certain = scopes[i].get(&kind) == Some(&Certainty::Certain);
                certain && by_name.contains(pkgs[i].name.as_str())
            };
            let more = beside_the_way(
                search,
                &wanted,
                &by_name,
                &there,
                several,
                settled,
                &mut choose,
            );
            for ((p, s), how) in pkgs.iter().zip(scopes.iter_mut()).zip(more) {
                let Some(how) = how else { continue };
                // Poetry 1 does not install what no name leads to.
                let certain = s.get(&kind) == Some(&Certainty::Certain);
                if certain && !by_name.contains(p.name.as_str()) {
                    s.remove(&kind);
                }
                add(s, kind, how);
            }
        }
        let optional = !wanted.optional.is_empty();
        if kind != Scope::Optional && optional && !one_each && pkgs.iter().any(said) {
            // The same with a Poetry that chooses the versions again: which are there
            // of the packages with several was not looked at.
            let own = wanted.of_kind(kind);
            let found = search.reach(&wanted.optional, &extras, None);
            let named = search.named(&own, &found);
            for (i, _) in named.iter().enumerate().filter(|(_, named)| **named) {
                more[i].insert(kind, Certainty::Open);
            }
        }
        let mut optional = starts.iter().filter(|s| s.scope == Scope::Optional);
        if kind == Scope::Optional && pkgs.iter().any(said) && optional.all(|s| s.poetry) {
            // Poetry 1 goes by names for a lockfile with groups too.
            for (p, s) in pkgs.iter().zip(scopes.iter_mut()) {
                let certain = s.get(&kind) == Some(&Certainty::Certain);
                let anyway = s.get(&Scope::Runtime) == Some(&Certainty::Certain);
                if certain && !anyway && !by_name.contains(p.name.as_str()) {
                    s.insert(kind, Certainty::ByTool);
                }
            }
        }
        if kind == Scope::Optional && !unmet.is_empty() {
            let met = wanted.of_extras().into_iter();
            let met = met.filter(|n| !unmet.contains(&std::ptr::from_ref(*n)));
            let found = search.reach(&met.collect::<Vec<_>>(), &extras, Some(&there));
            for (i, s) in scopes.iter_mut().enumerate() {
                if !found.has(i) && s.get(&kind) == Some(&Certainty::Certain) {
                    s.insert(kind, Certainty::ByTool);
                }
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
        // Of these, what one that chooses the versions again installs as well.
        let mut again = vec![false; pkgs.len()];
        if named.contains(&true) && one_each {
            let run = search.reach(&wanted.run, &extras, None).at;
            let ways = wanted.without_extras();
            let ways: Vec<_> = ways.iter().map(|w| all_of(&[&wanted.run, w])).collect();
            let how = search.named_again(&wanted.run, &extras, &ways, &run);
            again = how.iter().map(|h| *h == Some(Certainty::Certain)).collect();
        }
        let mut moved = vec![false; pkgs.len()];
        let of_dev = |(p, s): (&Entry, &Scopes)| s.is_empty() && !says(p, Scope::Runtime);
        if kind == Scope::Dev
            && pkgs.iter().any(|p| matches!(p.groups, Groups::Category(_)))
            && pkgs.iter().zip(&*scopes).any(of_dev)
        {
            let choice = several.then(|| choose(search, &wanted.run));
            let within = choice.as_ref().map(|c| c.allowed.as_slice());
            let found = search.reach(&wanted.run, &extras, within);
            moved = (0..pkgs.len()).map(|i| found.has(i)).collect();
        }
        // What a Poetry installs that chooses the versions again: it asks for no
        // group and marker of an entry.
        let by_needs = match one_each && pkgs.iter().any(said) {
            true if kind != Scope::Optional || wanted.locked => {
                Some(chosen_again(search, &wanted, kind, &by_name, &mut choose))
            }
            _ => None,
        };
        let mut leads: Option<Vec<bool>> = None;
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
                // `main` is also the word for what an extra and a group need. Where
                // something that is known leads to it, that says what it is for:
                // when it does so on no environment, nothing installs it. One that
                // the project itself has by now is still for the development.
                Groups::Category(main) => {
                    let none = scopes[i].is_empty() && !never[i];
                    let main = *main && !(kind == Scope::Runtime && p.extra);
                    let mut way = || a_way.get_or_insert_with(|| search.wide(&every))[i];
                    missing && none && (kind == Scope::Dev || main) && (!way() || moved[i])
                }
            };
            // A Poetry that goes by the groups in the lockfile installs it, from
            // version 2.3 on. One that chooses the versions again does not,
            // unless something needs it that is not known here. So it is for a group,
            // and with what is optional, where what is asked for leads to it by
            // names, but not there.
            let by_groups = match (kind, &by_needs) {
                (Scope::Runtime, _) => (p.extra || named[i]) && !again[i],
                (_, Some(by_needs)) if !by_needs[i].1 => leads.get_or_insert_with(|| match kind {
                    Scope::Optional => search.wide(&wanted.optional),
                    _ => search.wide(&wanted.of_kind(kind)),
                })[i],
                (Scope::Optional, None) => said(p) && never[i],
                _ => false,
            };
            if add {
                let how = match by_groups {
                    true => Certainty::ByTool,
                    false => Certainty::Certain,
                };
                scopes[i].insert(kind, how);
            }
        }
        if !one_each && pkgs.iter().any(said) {
            // With several versions of a package it can take another one than the
            // groups say.
            let of_kind = |s: &Scope| kind_of(*s) == kind;
            let certain = |i: &usize| {
                let mut all = scopes[*i].iter().filter(|(s, _)| of_kind(s));
                said(&pkgs[*i]) && all.any(|(_, how)| *how == Certainty::Certain)
            };
            let certain = (0..pkgs.len()).filter(certain).collect();
            let has = |i: usize| scopes[i].keys().any(of_kind);
            let again = taken_again(search, &wanted, kind, certain, has, &mut again_chosen);
            let how_left = match again.all {
                true => Certainty::ByTool,
                false => Certainty::PastLimit,
            };
            // It can install what the lockfile does not have for this scope.
            for (i, how) in again.taken.into_iter().enumerate() {
                let Some(how) = how else { continue };
                let how = match how {
                    Certainty::Certain => Certainty::ByTool,
                    how => how,
                };
                more[i].insert(kind, how);
            }
            for i in again.left {
                let all = scopes[i].iter_mut().filter(|(s, _)| of_kind(s));
                all.filter(|(_, how)| **how == Certainty::Certain)
                    .for_each(|(_, how)| *how = how_left);
            }
        }
        if let Some(by_needs) = by_needs {
            // It can install what the lockfile does not have for this scope.
            for (i, (how, _)) in by_needs.into_iter().enumerate() {
                let how = how.map(|how| match how {
                    Certainty::Certain => Certainty::ByTool,
                    how => how,
                });
                if let Some(how) = how.filter(|_| !scopes[i].contains_key(&kind)) {
                    more[i].insert(kind, how);
                }
            }
        }
        if kind == Scope::Runtime && more.iter().any(|m| !m.is_empty()) {
            let found = search.reach(&wanted.run, &extras, None);
            mark_direct(search, starts, &extras, &found, &mut more);
        }
    }
    // What the lockfile says of the other scopes does not go by these.
    for (s, more) in scopes.iter_mut().zip(more) {
        for (scope, how) in more {
            s.entry(scope).or_insert(how);
        }
    }
    never
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What some versions of Poetry do and others do not is not certain, whichever
    /// of them do it.
    #[test]
    fn what_versions_of_poetry_differ_in_is_not_certain() {
        use Certainty::{ByTool, Certain, Open, PastLimit};
        let of = |all: &[(Scope, Certainty)]| Use::In(all.iter().copied().collect());
        let run = |how: Certainty| of(&[(Scope::Runtime, how)]);
        let project = |how: Certainty| of(&[(Scope::Compile, how)]);
        let nowhere = Use::Nowhere(Scope::Dev);
        for (one, two, want) in [
            (run(Certain), run(Certain), run(Certain)),
            (run(Open), run(Open), run(Open)),
            (run(ByTool), run(ByTool), run(ByTool)),
            (run(Certain), nowhere.clone(), run(ByTool)),
            (run(ByTool), Use::Unknown, run(ByTool)),
            (run(Open), nowhere.clone(), run(Open)),
            (run(Open), run(Certain), run(Open)),
            (run(ByTool), run(Certain), run(ByTool)),
            (run(ByTool), run(Open), run(ByTool)),
            // That the limit was reached is said whatever the others do.
            (run(PastLimit), run(PastLimit), run(PastLimit)),
            (run(PastLimit), nowhere.clone(), run(PastLimit)),
            (run(PastLimit), run(Certain), run(PastLimit)),
            (run(PastLimit), run(Open), run(PastLimit)),
            (run(PastLimit), run(ByTool), run(PastLimit)),
            // What the project asks for itself is there at run time.
            (run(Certain), project(Certain), project(Certain)),
            (project(Open), run(Certain), project(Open)),
            (nowhere.clone(), nowhere.clone(), nowhere),
            (
                run(Certain),
                of(&[(Scope::Dev, Certain)]),
                of(&[(Scope::Runtime, ByTool), (Scope::Dev, ByTool)]),
            ),
        ] {
            assert_eq!(one.clone().or_by(two.clone()), want, "{one:?} {two:?}");
            assert_eq!(two.clone().or_by(one.clone()), want, "{two:?} {one:?}");
        }
    }

    /// Entries of one version say together what installs it, whichever is first.
    #[test]
    fn entries_of_one_version_agree() {
        use Certainty::{ByTool, Certain, Open};
        let of = |all: &[(Scope, Certainty)]| Use::In(all.iter().copied().collect());
        let one = of(&[(Scope::Runtime, Open), (Scope::Dev, Certain)]);
        let two = of(&[(Scope::Runtime, Certain), (Scope::Dev, ByTool)]);
        let both = of(&[(Scope::Runtime, Certain), (Scope::Dev, Certain)]);
        let project = of(&[(Scope::Compile, Open)]);
        let nowhere = Use::Nowhere(Scope::Dev);
        // The versions of the entries, what each is for, and all together.
        let check = |versions: &[u8], used: &[&Use], want: &[&Use]| {
            let mut used: Vec<Use> = used.iter().map(|u| (*u).clone()).collect();
            let all: Vec<usize> = (0..used.len()).collect();
            agree(&all, &mut used, |i| versions[i]);
            assert_eq!(used.iter().collect::<Vec<_>>(), want);
        };
        check(&[1, 1], &[&one, &two], &[&both, &both]);
        check(&[1, 1], &[&two, &one], &[&both, &both]);
        check(&[1, 1], &[&nowhere, &one], &[&one, &one]);
        check(&[1, 1], &[&one, &nowhere], &[&one, &one]);
        check(&[1, 1], &[&nowhere, &nowhere], &[&nowhere, &nowhere]);
        // Another version is on its own.
        check(
            &[1, 2, 1],
            &[&nowhere, &nowhere, &two],
            &[&two, &nowhere, &two],
        );
        // What the project needs itself is there at run time.
        let dev = of(&[(Scope::Compile, Open), (Scope::Dev, Certain)]);
        check(&[1, 1], &[&project, &one], &[&dev, &dev]);
    }
}
