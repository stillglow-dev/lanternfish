//! Which entry of a `Cargo.lock` each module of a snapshot starts from, and
//! whether what is declared still agrees with it.
//!
//! # What must hold for `read`
//!
//! The lockfile is one solution for all packages of the repository that it
//! holds. A change in one of them can add a package below another one, or
//! move it to another version. So a module is read only if **every** manifest
//! that decides on the content of the lockfile was read in full and agrees
//! with it: that of each member of the workspace, of each package that one of
//! them reaches by a path, also outside the workspace and through others, and
//! the patches of the root. The entry of such a package has to list what the
//! package asks for, all of it and nothing else. Whatever is not proven gives
//! `partial` with a reason. Only a module that declares nothing is read
//! whatever the others say: it has nothing indirect. That holds for a new
//! member too, which has no entry yet. But Cargo refuses the lockfile with
//! `--locked` until it has added one, so it is out of date for the others,
//! whatever the new member declares.
//!
//! A `Cargo.lock` does not say for which features it was made. If a manifest
//! asks for others of a crate, that crate can need more packages, and nothing
//! in the lockfile tells. So a module that reaches a crate from a registry or
//! a git repository, itself or through packages of this repository, is never
//! read: at best it is partial with a reason of its own
//! ([`StartsReason::FeaturesNotRecorded`]), and what the lockfile has is
//! there. Features of packages of this repository are compared.
//!
//! An entry can need a package that the lockfile does not have or that was
//! skipped. The modules that reach such an entry are partial.
//!
//! What can decide on the content, by Cargo's documentation:
//!
//! | Declared | |
//! |---|---|
//! | `[dependencies]`, `[build-dependencies]`, `[target.*]` | compared |
//! | `[dev-dependencies]` | compared for members, not locked for others; of a package on itself it brings in nothing |
//! | `version` | compared with the version locked |
//! | `path` | compared: name and version of the package there, and its own manifest; partial if that was not read |
//! | `git` with `branch`, `tag`, `rev` | compared |
//! | `registry-index` | compared |
//! | `registry` | partial, unless it is `crates-io` |
//! | `package` (a new name) | compared by the crate's own name |
//! | `workspace = true` | compared, with the entry of the workspace filled in |
//! | `optional` | compared: always locked for members, for others if a feature turns it on |
//! | `features`, `default-features = false`, `[features]` with `name/feature` | compared for packages of the repository; any other makes the module partial, also without them: see above |
//! | `base` | partial: it stands for a path in Cargo's configuration |
//! | `[workspace]`: `members`, `exclude`, `package.workspace` | compared; partial if they cannot be told |
//! | `[patch]` | compared with what the lockfile uses and with its list of unused ones, which has to be given by them; partial for a source or a patch from a registry |
//! | `[replace]` | partial |
//! | `[patch]` in `.cargo/config.toml` at or above the lockfile, or a `.cargo` there that is a link or a submodule | partial |
//! | `package.version` | compared: Cargo refuses the lockfile with `--locked` if the entry has another number. That of a package that only a patch leads to counts where something asks for it, and is partial if a range of the package has several locked versions to choose from |
//! | `package.name` | compared |
//! | `resolver`, `rust-version`, `[profile]`, `[lints]`, `links`, `paths` and `[source]` in the configuration | do not decide on whether a lockfile is accepted |

use super::super::join::{
    MISSING, NOT_COMPARED, Place, Ranges, STALE, before_comparing, leading_to,
};
use super::super::{LockModule, LockOccurrence, LockStart, StartKind, StartsReason, StartsState};
use super::*;
use crate::model::ModuleIdx;
use crate::parser::SourceFile;

#[cfg(test)]
mod tests;

/// Where a declaration takes a crate from.
#[derive(Debug, Clone, Copy)]
pub(crate) enum From<'m> {
    /// A registry.
    Registry(Index<'m>),
    /// A folder: the place in [`Covered::packages`] of the package there.
    /// `None` when it was not read.
    Path(Option<usize>),
    /// A git repository, and the branch, tag or commit in it:
    /// `("branch", "main")`.
    Git {
        url: &'m str,
        at: Option<(&'static str, &'m str)>,
    },
}

/// Which registry a declaration names.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Index<'m> {
    CratesIo,
    /// Another one by its name. A lockfile has only addresses, and what the
    /// name stands for is in the configuration of Cargo. So it does not agree
    /// with crates.io, and whether it agrees with another one is not known.
    Named,
    /// The one with this address.
    At(&'m str),
}

/// What a declaration asks for.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Wants<'m> {
    Crate {
        range: Option<&'m str>,
        from: From<'m>,
    },
    /// It has a field that is not what Cargo takes there.
    Unclear,
    /// It points to an entry of the workspace that is not there.
    Nothing,
}

/// One declaration of a `Cargo.toml`, with what it inherits filled in.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Declared<'m> {
    /// The crate's own name, not the one it is given here.
    pub(crate) name: &'m str,
    pub(crate) wants: Wants<'m>,
}

/// Whether the lockfile has to hold a package.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Held {
    Always,
    /// A patch leads to it, and nothing has to use that.
    IfUsed,
    /// It may be a member or not. That says nothing of the others.
    Unsure,
}

/// A package of the repository, or a workspace that is none.
#[derive(Debug)]
pub(crate) struct Package<'m> {
    /// `None` for a workspace that is no package.
    pub(crate) name: Option<&'m str>,
    /// `None` when it is not stated.
    pub(crate) version: Option<&'m str>,
    /// Whether the manifest was read in full.
    pub(crate) in_full: bool,
    /// Whether `declared` is all that decides on its entry.
    pub(crate) known: bool,
    /// Whether some of that goes by the features that others ask for.
    pub(crate) has_choices: bool,
    pub(crate) held: Held,
    /// Whether it has dependencies, also ones that are not locked.
    pub(crate) declares: bool,
    /// Whether it asks for itself, for its own tests. Cargo lists that.
    pub(crate) tests_itself: bool,
    /// Those that are locked.
    pub(crate) declared: Vec<Declared<'m>>,
}

/// What a patch puts in the place of a crate.
#[derive(Debug, Clone, Copy)]
pub(crate) enum By<'m> {
    /// The package at this place in [`Covered::packages`].
    Path(usize),
    Other(From<'m>),
    /// A folder that was not read, or a field that is not clear.
    Unread,
}

/// One entry of `[patch]`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Patch<'m> {
    /// The crate's own name.
    pub(crate) name: &'m str,
    /// The source in which it is patched: `crates-io`, the name of another
    /// registry, or an address.
    pub(crate) of: &'m str,
    pub(crate) range: Option<&'m str>,
    pub(crate) by: By<'m>,
}

/// A module that a lockfile is in force for.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Module {
    pub(crate) module: ModuleIdx,
    /// Its place in [`Covered::packages`].
    pub(crate) package: usize,
    /// Whether it is sure that this lockfile is the one in force.
    pub(crate) in_force: bool,
}

/// All that decides on what one lockfile holds.
#[derive(Debug)]
pub(crate) struct Covered<'m> {
    pub(crate) packages: Vec<Package<'m>>,
    pub(crate) patches: Vec<Patch<'m>>,
    pub(crate) has_replace: bool,
    /// Whether there is nothing else that decides.
    pub(crate) all_known: bool,
    pub(crate) modules: Vec<Module>,
}

/// Read a lockfile and join it with the modules it is in force for.
pub(crate) fn occurrence(
    file: &SourceFile,
    covered: &Covered<'_>,
    limits: &Limits,
    caps: &LockCaps,
) -> LockOccurrence {
    let (graph, modules) = read_beside(&file.bytes, limits, caps, |graph, beside| {
        let lacks = beside.map(|b| {
            let edges = graph.edges.iter().map(|e| (e.parent, e.child));
            leading_to(graph.entries.len(), edges, b.gaps.iter().copied())
        });
        let mut lookup = beside.map(|b| Lookup::new(graph, b, covered, caps));
        let states = lookup.as_mut().map(|l| {
            let packages = l.packages();
            States {
                whole: l.whole(&packages),
                packages,
                has_features: reach_elsewhere(covered),
                lacks: lacks.unwrap_or_default(),
            }
        });
        let own = lookup.map(|l| l.own).unwrap_or_default();
        covered
            .modules
            .iter()
            .map(|m| start(m, covered, &own, states.as_ref()))
            .collect()
    });
    let mut o = LockOccurrence::read(file.path.clone(), file.blob_oid.clone(), graph);
    o.modules = modules;
    o
}

/// What is known of a lockfile whose entries were read.
struct States {
    /// Of each package, by its own manifest.
    packages: Vec<StartsState>,
    whole: StartsState,
    /// Whether each package reaches something with features that the lockfile
    /// does not say.
    has_features: Vec<bool>,
    /// Whether each entry reaches one that needs a package without an entry.
    lacks: Vec<bool>,
}

/// Whether each package reaches a crate from elsewhere, itself or through
/// packages of the repository. A patch in the place of such a crate counts as
/// one if what it needs goes by its features: others can turn them on.
fn reach_elsewhere(covered: &Covered<'_>) -> Vec<bool> {
    let packages = &covered.packages;
    let mut out = vec![false; packages.len()];
    let mut users: Vec<Vec<usize>> = vec![Vec::new(); packages.len()];
    let mut next: Vec<usize> = Vec::new();
    for p in &covered.patches {
        if let By::Path(i) = p.by
            && packages[i].has_choices
        {
            next.push(i);
        }
    }
    for (i, p) in packages.iter().enumerate() {
        for d in &p.declared {
            match d.wants {
                Wants::Crate {
                    from: From::Path(to),
                    ..
                } => {
                    if let Some(to) = to {
                        users[to].push(i);
                    }
                }
                Wants::Crate { .. } => next.push(i),
                Wants::Unclear | Wants::Nothing => {}
            }
        }
    }
    while let Some(i) = next.pop() {
        if !std::mem::replace(&mut out[i], true) {
            next.append(&mut users[i]);
        }
    }
    out
}

/// What of a lockfile the modules are looked up in.
struct Lookup<'g> {
    graph: &'g LockGraph,
    caps: &'g LockCaps,
    texts: Texts<'g>,
    ranges: Ranges<'g>,
    crates_io: [u32; 2],
    versioned: bool,
    /// Where each entry comes from; `None` for a package of this repository.
    sources: Vec<Option<Source<'g>>>,
    beside: &'g Beside<'g>,
    covered: &'g Covered<'g>,
    /// The entry of each package.
    own: Vec<Option<u32>>,
    /// Those that a patch leads to: the crate's name, and the source in
    /// which it is patched.
    patched: HashMap<u32, (&'g str, &'g str)>,
    /// The unused ones that a patch gives, each by where its version stands.
    given: HashSet<Place<'g>>,
    /// The entries by the number of their name.
    named: HashMap<u32, Vec<u32>>,
    /// The names of the entries as numbers.
    names: HashMap<&'g str, u32>,
    /// Those of the declarations; `None` for one that no entry has.
    declared: HashMap<Place<'g>, Option<u32>>,
    /// The children of each local entry, by the number of their name.
    children: HashMap<(u32, u32), Vec<u32>>,
    /// The numbers of those names.
    listed: HashMap<u32, Vec<u32>>,
    /// The packages of which something that is not in the repository can turn
    /// features on: see [`turned_on_from_elsewhere`].
    turned_on: Vec<bool>,
}

/// What the lockfile has to say on one declaration.
struct Compared {
    state: StartsState,
    /// The number of the name.
    name: Option<u32>,
    /// The children that are what is asked for.
    met: Vec<u32>,
}

/// The declarations of one package on one name.
#[derive(Default)]
struct Claims {
    /// The children that one of them is met by and by no other.
    sure: HashSet<u32>,
    /// The children that are among several for one of them.
    one_of: HashSet<u32>,
    /// How many have several.
    open: usize,
}

impl<'g> Lookup<'g> {
    fn new(
        graph: &'g LockGraph,
        beside: &'g Beside<'g>,
        covered: &'g Covered<'g>,
        caps: &'g LockCaps,
    ) -> Self {
        let mut names: HashMap<&str, u32> = HashMap::new();
        let mut named: HashMap<u32, Vec<u32>> = HashMap::new();
        for (n, e) in graph.entries.iter().enumerate() {
            let next = names.len() as u32;
            let name = *names.entry(&e.name).or_insert(next);
            named.entry(name).or_default().push(n as u32);
        }
        let mut children: HashMap<(u32, u32), Vec<u32>> = HashMap::new();
        let mut listed: HashMap<u32, Vec<u32>> = HashMap::new();
        for e in &graph.edges {
            let entry = |n: u32| graph.entries.get(n as usize);
            if let (Some(parent), Some(child)) = (entry(e.parent), entry(e.child)) {
                if parent.source == EntrySource::Local
                    && let Some(name) = names.get(child.name.as_str())
                {
                    let same = children.entry((e.parent, *name)).or_default();
                    if same.is_empty() {
                        listed.entry(e.parent).or_default().push(*name);
                    }
                    same.push(e.child);
                }
            }
        }
        let declared: usize = covered.packages.iter().map(|p| p.declared.len()).sum();
        let size = declared + graph.entries.len();
        let mut texts = Texts::default();
        let crates_io = CRATES_IO.map(|url| texts.number(url, Form::Index));
        let sources = beside
            .sources
            .iter()
            .map(|s| Some(source(&mut texts, (*s)?, beside.versioned)))
            .collect();
        let own = own_entries(graph, covered, caps);
        let mut out = Lookup {
            graph,
            caps,
            texts,
            ranges: Ranges::new(Ecosystem::Cargo, size, caps),
            crates_io,
            versioned: beside.versioned,
            sources,
            beside,
            turned_on: turned_on_from_elsewhere(graph, covered, &own),
            own,
            covered,
            names,
            declared: HashMap::new(),
            children,
            listed,
            patched: HashMap::new(),
            given: HashSet::new(),
            named,
        };
        for p in &covered.patches {
            for n in out.led_to(p) {
                out.patched.insert(n, (p.name, p.of));
            }
        }
        out
    }

    /// The entries of a name; `None` for too many.
    fn entries_of(&mut self, name: &'g str) -> Option<Vec<u32>> {
        let all = self.name(name).and_then(|n| self.named.get(&n));
        match all {
            None => Some(Vec::new()),
            Some(all) if all.len() > self.caps.candidates => None,
            Some(all) => Some(all.clone()),
        }
    }

    /// The entries that a patch leads to.
    fn led_to(&mut self, p: &Patch<'g>) -> Vec<u32> {
        match p.by {
            By::Path(i) => self.own[i].into_iter().collect(),
            By::Other(from @ From::Git { .. }) => {
                let from = asked(&mut self.texts, from, self.versioned);
                let mut all = self.entries_of(p.name).unwrap_or_default();
                all.retain(|n| self.is_from(from, *n));
                all
            }
            By::Other(_) | By::Unread => Vec::new(),
        }
    }

    /// The state of each package by its own manifest.
    fn packages(&mut self) -> Vec<StartsState> {
        let covered = self.covered;
        let of = |(i, p)| match self.package(i, p) {
            // Which of its optional dependencies are locked goes by features
            // that no manifest here asks for.
            STALE if self.turned_on[i] => NOT_COMPARED,
            state => state,
        };
        covered.packages.iter().enumerate().map(of).collect()
    }

    fn package(&mut self, i: usize, p: &'g Package<'g>) -> StartsState {
        let mut state = before_comparing(p.in_full, p.declares, true);
        let covered = self.covered;
        if !p.known {
            state = state.first(NOT_COMPARED);
        }
        let Some(own) = self.own[i] else {
            // One that declares nothing needs nothing.
            return match p.declares {
                true => state.first(StartsState::NoOwnEntry),
                false => state,
            };
        };
        if self.graph.status().edges_state() == LockState::NotRead {
            return state.first(if p.declares { NOT_COMPARED } else { state });
        }
        let entry = self.graph.entries.get(own as usize);
        let has_moved = entry.is_some_and(|e| p.version != Some(e.version.as_str()));
        let mut claims: HashMap<u32, Claims> = HashMap::new();
        // The names of what cannot be compared. The rest still is.
        let mut open: HashSet<u32> = HashSet::new();
        let mut all_open = !p.known;
        for d in &p.declared {
            let compared = self.compare(own, d);
            if has_moved && self.has_choice(d) {
                state = state.first(NOT_COMPARED);
            }
            state = state.first(compared.state);
            if compared.state == NOT_COMPARED {
                match self.name(d.name) {
                    // Of a field that is not clear the name can be another.
                    Some(name) if !matches!(d.wants, Wants::Unclear) => {
                        open.insert(name);
                    }
                    _ => all_open = true,
                }
            }
            let Some(name) = compared.name else {
                continue;
            };
            let claims = claims.entry(name).or_default();
            match compared.met[..] {
                [] => {}
                [one] => {
                    claims.sure.insert(one);
                }
                _ => {
                    claims.one_of.extend(compared.met);
                    claims.open += 1;
                }
            }
        }
        if state == STALE && covered.has_replace {
            // What takes the place of a crate is not compared.
            return NOT_COMPARED;
        }
        if state == StartsState::Read || !p.declares || (state == NOT_COMPARED && !all_open) {
            // What is listed and not asked for any more leads to packages
            // that Cargo would drop.
            let empty = Claims::default();
            for name in self.listed.get(&own).map_or(&[][..], Vec::as_slice) {
                if open.contains(name) {
                    continue;
                }
                let claims = claims.get(name).unwrap_or(&empty);
                let listed = self.children.get(&(own, *name));
                let rest = listed.into_iter().flatten();
                let is_asked = |n: &u32| claims.sure.contains(n) || (p.tests_itself && *n == own);
                let rest: Vec<&u32> = rest.filter(|n| !is_asked(n)).collect();
                if rest.is_empty() {
                    continue;
                }
                if rest.len() > claims.open || rest.iter().any(|n| !claims.one_of.contains(n)) {
                    return STALE;
                }
                // The one that has several may be met by another one, and
                // this one be left from before.
                state = NOT_COMPARED;
            }
        }
        state
    }

    /// The state of the lockfile as a whole: every package that it has to
    /// hold counts for each module.
    fn whole(&mut self, packages: &[StartsState]) -> StartsState {
        let rest = self.rest();
        let all = self.covered.packages.iter().zip(&self.own).zip(packages);
        all.filter(|((p, own), _)| match p.held {
            Held::Always => true,
            Held::IfUsed => own.is_some(),
            Held::Unsure => false,
        })
        .fold(rest, |whole, ((p, own), state)| {
            let whole = whole.first(self.version_of(p, *own));
            whole.first(match state {
                // Cargo adds an entry for it, whatever it declares.
                StartsState::Read if own.is_none() && p.name.is_some() => self.without_entry(),
                StartsState::Read => StartsState::Read,
                StartsState::NoOwnEntry => STALE,
                StartsState::Partial(StartsReason::StaleLockfile) => STALE,
                _ => NOT_COMPARED,
            })
        })
    }

    /// What it says that a package which declares nothing has no entry: it is
    /// new, unless an entry was not read.
    fn without_entry(&self) -> StartsState {
        match self.graph.status().entries_state() {
            LockState::Read => STALE,
            _ => NOT_COMPARED,
        }
    }

    /// Whether the entry of a package has the version of its manifest. If not,
    /// Cargo refuses the file with `--locked`, and whoever needs the package
    /// has it in another version than is listed. What a patch leads to is
    /// looked at in [`Lookup::patch`].
    fn version_of(&self, p: &Package<'_>, own: Option<u32>) -> StartsState {
        let entry = own.and_then(|n| self.graph.entries.get(n as usize));
        match (entry, p.version) {
            _ if p.held != Held::Always => StartsState::Read,
            (None, _) => StartsState::Read,
            (Some(e), version) if e.version == version.unwrap_or("0.0.0") => StartsState::Read,
            (_, Some(_)) => STALE,
            (_, None) => NOT_COMPARED,
        }
    }

    /// What else decides on the content: the patches, and packages of the
    /// repository that the lockfile has and no manifest accounts for.
    fn rest(&mut self) -> StartsState {
        let covered = self.covered;
        let mut state = StartsState::Read;
        if !covered.all_known || covered.has_replace {
            state = NOT_COMPARED;
        }
        let mut are_known = covered.all_known;
        for p in &covered.patches {
            let found = self.patch(p);
            are_known &= found != NOT_COMPARED;
            state = state.first(found);
        }
        // Cargo drops one from the list as soon as nothing gives it any more.
        let beside = self.beside;
        let mut unused = beside.unused.values().flatten();
        if unused.any(|u| !self.given.contains(&Place(u.version))) {
            state = state.first(if are_known { STALE } else { NOT_COMPARED });
        }
        // What is not accounted for can belong to one that was not read.
        let all_known = covered.all_known && covered.packages.iter().all(|p| p.known);
        let held: HashSet<u32> = self.own.iter().flatten().copied().collect();
        for (n, e) in self.graph.entries.iter().enumerate() {
            let is_known =
                e.source != EntrySource::Local || held.contains(&(n as u32)) || covered.has_replace;
            let is_replaced = e.flags.is_some_and(|f| f & flag::REPLACED != 0);
            if is_replaced && !covered.has_replace {
                state = state.first(STALE);
            }
            if !is_known {
                state = state.first(if all_known { STALE } else { NOT_COMPARED });
            }
        }
        // Only a patch leads from a package of a registry to one that is in
        // none, and from one that is not in the repository to one that is.
        // Which features a package from elsewhere asks for is not known.
        let own = covered.packages.iter().zip(&self.own);
        let choices: HashSet<u32> = own
            .filter_map(|(p, own)| own.filter(|_| p.has_choices))
            .collect();
        for e in &self.graph.edges {
            let entry = |n: u32| self.graph.entries.get(n as usize);
            let (Some(parent), Some(child)) = (entry(e.parent), entry(e.child)) else {
                continue;
            };
            if parent.source != EntrySource::Local && choices.contains(&e.child) {
                state = state.first(NOT_COMPARED);
            }
            let asks_for_patch = match (parent.source, child.source) {
                (EntrySource::Registry, EntrySource::Registry) | (EntrySource::Local, _) => None,
                (EntrySource::Git, EntrySource::Registry) => None,
                (EntrySource::Git, EntrySource::Git) => {
                    let repository = |n: u32| match self.sources.get(n as usize) {
                        Some(Some(Source::Git(url, _))) => Some(*url),
                        _ => None,
                    };
                    // A repository can depend on another one.
                    (repository(e.parent) != repository(e.child)).then_some(NOT_COMPARED)
                }
                _ => Some(STALE),
            };
            let Some(without) = asks_for_patch else {
                continue;
            };
            if !self.patched.contains_key(&e.child) {
                state = state.first(without);
            }
        }
        state
    }

    /// A patch is in use, or the lockfile says that it is not. One that it
    /// does not know was added later.
    fn patch(&mut self, p: &Patch<'g>) -> StartsState {
        let of = match p.of {
            "crates-io" => Asked::CratesIo,
            url if self.texts.is_url(url) => {
                let git = From::Git { url, at: None };
                asked(&mut self.texts, git, self.versioned)
            }
            _ => return NOT_COMPARED,
        };
        let Some(all) = self.entries_of(p.name) else {
            return NOT_COMPARED;
        };
        let beside = self.beside;
        let unused = beside.unused.get(&compared_name(p.name));
        let unused = unused.map_or(&[][..], Vec::as_slice);
        if unused.len() > self.caps.candidates {
            return NOT_COMPARED;
        }
        let used = self.led_to(p).first().copied();
        let used = used.and_then(|n| self.graph.entries.get(n as usize));
        match p.by {
            By::Unread | By::Other(From::Registry(_) | From::Path(_)) => return NOT_COMPARED,
            By::Path(i) => {
                let package = &self.covered.packages[i];
                if package.name != Some(p.name) {
                    return STALE;
                }
                let version = package.version.unwrap_or("0.0.0");
                // An entry has no such version, and many patches can lead here.
                if version.len() > self.caps.version_bytes {
                    return NOT_COMPARED;
                }
                let is_this = |u: &&Unused<'_>| u.source.is_none() && u.version == version;
                let is_given = self.give(unused.iter().filter(is_this));
                if used.is_some_and(|e| e.version != version) {
                    // The new one can be a version that nobody asks for.
                    return NOT_COMPARED;
                }
                if !is_given && used.is_none() {
                    return STALE;
                }
            }
            By::Other(from) => {
                let from = asked(&mut self.texts, from, self.versioned);
                let mut given: Vec<&'g Unused<'g>> = Vec::new();
                for u in unused {
                    let at = u.source;
                    let at = at.map(|at| source(&mut self.texts, at, self.versioned));
                    given.extend(is_same(from, at).then_some(u));
                }
                let is_given = self.give(given);
                if let Some(e) = used {
                    match p
                        .range
                        .map(|range| self.ranges.satisfied(range, &e.version))
                    {
                        None | Some(Some(true)) => {}
                        Some(Some(false)) => return STALE,
                        Some(None) => return NOT_COMPARED,
                    }
                } else if !is_given {
                    return STALE;
                }
            }
        }
        // It is there, and so is a version from the patched source in whose
        // place Cargo could have taken it: then it can be there for another
        // reason, and the patch be new.
        let class = |n: &u32| {
            self.graph
                .entries
                .get(*n as usize)
                .map(|e| compatible_class(&e.version))
        };
        let is_open = used.is_some_and(|used| {
            let used = Some(compatible_class(&used.version));
            all.iter().any(|n| self.is_of(of, *n) && class(n) == used)
        });
        if is_open {
            NOT_COMPARED
        } else {
            StartsState::Read
        }
    }

    /// Note the unused ones that a patch gives. Whether there are any.
    fn give(&mut self, unused: impl IntoIterator<Item = &'g Unused<'g>>) -> bool {
        let mut any = false;
        for u in unused {
            self.given.insert(Place(u.version));
            any = true;
        }
        any
    }

    /// Whether an entry is from the source that a patch is for, whatever
    /// branch, tag or commit it has.
    fn is_of(&self, of: Asked, n: u32) -> bool {
        match (of, self.sources.get(n as usize)) {
            (Asked::Git(url, _), Some(Some(Source::Git(repository, _)))) => url == *repository,
            // The address of another registry.
            (Asked::Git(..), Some(Some(Source::Index(_)))) => true,
            _ => self.is_from(of, n),
        }
    }

    /// Whether an entry comes from where a crate is asked for.
    fn is_from(&self, from: Asked, n: u32) -> bool {
        let n = n as usize;
        let (Some(e), Some(source)) = (self.graph.entries.get(n), self.sources.get(n)) else {
            return false;
        };
        match from {
            // The address of a folder is none of a registry.
            Asked::Git(..) => is_same(from, *source),
            _ => {
                e.source == EntrySource::Registry
                    && match (from, source) {
                        (Asked::CratesIo, Some(Source::Index(n))) => self.crates_io.contains(n),
                        (Asked::Named, Some(Source::Index(n))) => !self.crates_io.contains(n),
                        _ => is_same(from, *source),
                    }
            }
        }
    }

    /// The number of a declared name; `None` for one that no entry has.
    fn name(&mut self, declared: &'g str) -> Option<u32> {
        if let Some(known) = self.declared.get(&Place(declared)) {
            return *known;
        }
        let name = self.names.get(compared_name(declared).as_str()).copied();
        self.declared.insert(Place(declared), name);
        name
    }

    /// Cargo merges the sections of a manifest, but lists a crate once per
    /// version. So a declaration agrees if one of them is what it asks for.
    fn compare(&mut self, own: u32, d: &Declared<'g>) -> Compared {
        let only = |state| Compared {
            state,
            name: None,
            met: Vec::new(),
        };
        let (range, from) = match d.wants {
            Wants::Crate { range, from } => (range, from),
            Wants::Unclear => return only(NOT_COMPARED),
            Wants::Nothing => return only(STALE),
        };
        let Some(name) = self.name(d.name) else {
            return only(STALE);
        };
        let to = match from {
            From::Path(None) => return only(NOT_COMPARED),
            From::Path(Some(i)) => {
                let package = &self.covered.packages[i];
                if package.name != Some(d.name) {
                    // Cargo finds no such package in the folder.
                    return only(STALE);
                }
                Some((self.own[i], package.version.unwrap_or("0.0.0")))
            }
            _ => None,
        };
        let listed = self.children.get(&(own, name));
        let listed = listed.map_or(&[][..], Vec::as_slice);
        if listed.len() > self.caps.candidates {
            return only(NOT_COMPARED);
        }
        let asked_from = asked(&mut self.texts, from, self.versioned);
        let mut out = Compared {
            state: STALE,
            name: Some(name),
            met: Vec::new(),
        };
        for n in listed {
            let version = match to {
                Some((entry, version)) if entry == Some(*n) => version,
                Some(_) => continue,
                None if self.is_from(asked_from, *n) || self.is_patched(d.name, from, *n) => {
                    &self.graph.entries[*n as usize].version
                }
                None => continue,
            };
            match range.map(|range| self.ranges.satisfied(range, version)) {
                None | Some(Some(true)) => out.met.push(*n),
                Some(Some(false)) => {}
                Some(None) => out.state = NOT_COMPARED,
            }
        }
        if !out.met.is_empty() {
            // Which registry has the name is not known.
            out.state = match from {
                From::Registry(Index::Named) => NOT_COMPARED,
                _ => StartsState::Read,
            };
        }
        out
    }

    /// Whether more than one entry is what is asked for. For a package with
    /// a new version Cargo chooses among them again.
    fn has_choice(&mut self, d: &Declared<'g>) -> bool {
        let Wants::Crate { range, from } = d.wants else {
            return false;
        };
        if matches!(from, From::Path(_)) {
            return false;
        }
        let Some(all) = self.entries_of(d.name) else {
            return true;
        };
        let asked_from = asked(&mut self.texts, from, self.versioned);
        let mut found = 0;
        for n in all {
            let entries = &self.graph.entries;
            if (self.is_from(asked_from, n) || self.is_patched(d.name, from, n))
                && range.is_none_or(|range| {
                    let fits = self.ranges.satisfied(range, &entries[n as usize].version);
                    fits != Some(false)
                })
            {
                found += 1;
            }
        }
        found > 1
    }

    /// Whether a patch leads from what is asked for to this entry.
    fn is_patched(&self, name: &str, from: From<'g>, n: u32) -> bool {
        self.patched.get(&n).is_some_and(|(patched, of)| {
            *patched == name
                && match from {
                    From::Registry(Index::CratesIo) => *of == "crates-io",
                    _ => *of != "crates-io",
                }
        })
    }
}

/// The entry of each package. If its version is not the manifest's but no
/// other one has the name, only that number is out of date: Cargo changes it
/// without looking for other packages. Two packages with one name and version
/// have none: Cargo refuses that, so one of them is no member, and the
/// lockfile does not say which.
fn own_entries(graph: &LockGraph, covered: &Covered<'_>, caps: &LockCaps) -> Vec<Option<u32>> {
    let mut local: HashMap<&str, Vec<u32>> = HashMap::new();
    for (n, e) in graph.entries.iter().enumerate() {
        if e.source == EntrySource::Local {
            local.entry(&e.name).or_default().push(n as u32);
        }
    }
    let names = covered.packages.iter();
    let names: Vec<Option<String>> = names
        .map(|p| Some(normalize_name(Ecosystem::Cargo, p.name?)))
        .collect();
    let mut versions: HashMap<&str, HashMap<Option<&str>, usize>> = HashMap::new();
    for (name, p) in names.iter().zip(&covered.packages) {
        if let Some(name) = name {
            let same = versions.entry(name).or_default();
            *same.entry(p.version).or_default() += 1;
        }
    }
    let of = |(name, p): (&Option<String>, &Package<'_>)| {
        let name = name.as_deref()?;
        let same = versions.get(name)?;
        if same.get(&p.version).copied().unwrap_or_default() > 1 {
            return None;
        }
        let all = local.get(name)?;
        if all.len() > caps.candidates {
            return None;
        }
        let version = |n: &&u32| {
            let e = graph.entries.get(**n as usize);
            e.is_some_and(|e| p.version == Some(e.version.as_str()))
        };
        match (all.iter().find(version), all.as_slice()) {
            (Some(n), _) => Some(*n),
            (None, [n]) if same.len() == 1 => Some(*n),
            _ => None,
        }
    };
    names.iter().zip(&covered.packages).map(of).collect()
}

/// The packages with optional dependencies of which a crate from elsewhere can
/// turn features on: those that such a crate leads to in the lockfile, by a
/// patch, and those that one of them leads to.
fn turned_on_from_elsewhere(
    graph: &LockGraph,
    covered: &Covered<'_>,
    own: &[Option<u32>],
) -> Vec<bool> {
    let mut out = vec![false; covered.packages.len()];
    let own = own.iter().zip(&covered.packages).enumerate();
    let choices: HashMap<u32, usize> = own
        .filter(|(_, (_, p))| p.has_choices)
        .filter_map(|(i, (own, _))| Some(((*own)?, i)))
        .collect();
    if choices.is_empty() {
        return out;
    }
    let mut leads: HashMap<u32, Vec<usize>> = HashMap::new();
    let mut next: Vec<usize> = Vec::new();
    let mut entries: HashMap<usize, u32> = HashMap::new();
    for e in &graph.edges {
        let Some(to) = choices.get(&e.child) else {
            continue;
        };
        entries.insert(*to, e.child);
        match graph.entries.get(e.parent as usize).map(|p| p.source) {
            Some(EntrySource::Local) => leads.entry(e.parent).or_default().push(*to),
            _ => next.push(*to),
        }
    }
    while let Some(i) = next.pop() {
        if !std::mem::replace(&mut out[i], true) {
            let to = entries.get(&i).and_then(|n| leads.remove(n));
            next.extend(to.into_iter().flatten());
        }
    }
    out
}

/// The part of a version that two versions share if one can take the place
/// of the other.
fn compatible_class(version: &str) -> &str {
    let mut end = 0;
    for part in version.split('.') {
        end += part.len();
        if part != "0" {
            break;
        }
        end += 1;
    }
    version.get(..end).unwrap_or(version)
}

/// A declared name in the form in which names are compared.
pub(crate) fn compared_name(name: &str) -> String {
    #[cfg(test)]
    tests::NAMES_READ.with(|n| n.set(n.get() + 1));
    normalize_name(Ecosystem::Cargo, name)
}

/// `states`: `None` when the entries were not read.
fn start(
    m: &Module,
    covered: &Covered<'_>,
    own: &[Option<u32>],
    states: Option<&States>,
) -> LockModule {
    let p = &covered.packages[m.package];
    let own = own.get(m.package).copied().flatten();
    let mut out = LockModule {
        module: m.module,
        state: before_comparing(p.in_full, p.declares, states.is_some()),
        starts: Vec::new(),
    };
    out.starts.extend(own.map(|entry| LockStart {
        entry,
        kind: StartKind::Own,
    }));
    if !m.in_force {
        // Another lockfile can be, so that this one lacks something, or has
        // it, says nothing.
        out.state = out.state.first(NOT_COMPARED);
        return out;
    }
    let Some(states) = states else {
        return out;
    };
    let own = states.packages[m.package];
    if p.declares {
        out.state = out.state.first(own).first(states.whole);
        if out.starts.iter().any(|s| states.lacks[s.entry as usize]) {
            out.state = out.state.first(MISSING);
        }
        if states.has_features[m.package] {
            out.state = out
                .state
                .first(StartsState::Partial(StartsReason::FeaturesNotRecorded));
        }
    } else if own == STALE {
        // It has nothing indirect, whatever the others say, but its entry
        // still leads to something.
        out.state = out.state.first(STALE);
    }
    out
}

/// Texts as numbers: two are equal in the form that is compared if they have
/// the same number. Each text is put in that form once, however many
/// declarations inherit it and however many entries it is compared with.
#[derive(Default)]
struct Texts<'t> {
    numbers: HashMap<String, u32>,
    seen: HashMap<(Place<'t>, Form), u32>,
    /// Whether a text is an address. Many patches stand below one.
    urls: HashMap<Place<'t>, bool>,
}

/// The form in which a text is compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Form {
    /// The address of a repository.
    Repository,
    /// That of a registry.
    Index,
    AsWritten,
    /// As it stands in an address.
    Escaped,
}

impl<'t> Texts<'t> {
    fn is_url(&mut self, text: &'t str) -> bool {
        let read = || {
            #[cfg(test)]
            tests::URLS_READ.with(|n| n.set(n.get() + 1));
            text.contains("://")
        };
        *self.urls.entry(Place(text)).or_insert_with(read)
    }

    fn number(&mut self, text: &'t str, form: Form) -> u32 {
        if let Some(n) = self.seen.get(&(Place(text), form)) {
            return *n;
        }
        let compared = match form {
            Form::Repository => canonical_url(text),
            // Only the older kind of address has a mark that is not part of
            // it.
            Form::Index => canonical_url(text.strip_prefix("registry+").unwrap_or(text)),
            Form::AsWritten => text.to_string(),
            Form::Escaped => form_encoded(text),
        };
        let next = self.numbers.len() as u32;
        let n = *self.numbers.entry(compared).or_insert(next);
        self.seen.insert((Place(text), form), n);
        n
    }
}

/// [`From`] with its texts as numbers.
#[derive(Debug, Clone, Copy)]
enum Asked {
    CratesIo,
    Named,
    Index(u32),
    Path,
    /// The repository, and what is asked for in it.
    Git(u32, Option<AskedAt>),
}

/// A branch, tag or commit that is asked for.
#[derive(Debug, Clone, Copy)]
struct AskedAt {
    kind: &'static str,
    /// Version 4 escapes the name as in a form, older ones do not.
    written: u32,
    escaped: u32,
}

fn asked<'t>(texts: &mut Texts<'t>, from: From<'t>, versioned: bool) -> Asked {
    match from {
        From::Registry(Index::CratesIo) => Asked::CratesIo,
        From::Registry(Index::Named) => Asked::Named,
        From::Registry(Index::At(url)) => Asked::Index(texts.number(url, Form::Index)),
        From::Path(_) => Asked::Path,
        From::Git { url, at } => {
            let at = at.filter(|at| !implied(*at, versioned));
            let at = at.map(|(kind, name)| AskedAt {
                kind,
                written: texts.number(name, Form::AsWritten),
                escaped: texts.number(name, Form::Escaped),
            });
            Asked::Git(texts.number(url, Form::Repository), at)
        }
    }
}

/// Where an entry comes from, with its texts as numbers.
#[derive(Debug, Clone, Copy)]
enum Source<'g> {
    /// A registry. Cargo writes the one that was asked for, also when it is
    /// replaced by another one.
    Index(u32),
    /// A repository, and the kind and name of the branch, tag or commit.
    Git(u32, Option<(&'g str, u32)>),
}

fn source<'g>(texts: &mut Texts<'g>, source: &'g str, versioned: bool) -> Source<'g> {
    let Some(git) = source.strip_prefix("git+") else {
        return Source::Index(texts.number(source, Form::Index));
    };
    // After `#` comes the commit that it was then.
    let git = git.split('#').next().unwrap_or(git);
    let (url, query) = match git.split_once('?') {
        Some((url, query)) => (url, Some(query)),
        None => (git, None),
    };
    let at = query
        .map(|q| q.split_once('=').unwrap_or((q, "")))
        .filter(|at| !implied(*at, versioned))
        .map(|(kind, name)| (kind, texts.number(name, Form::AsWritten)));
    Source::Git(texts.number(url, Form::Repository), at)
}

fn is_same(asked: Asked, source: Option<Source<'_>>) -> bool {
    match (asked, source) {
        (Asked::Index(asked), Some(Source::Index(n))) => asked == n,
        (Asked::Git(asked, at), Some(Source::Git(n, locked_at))) => {
            asked == n && same_at(at, locked_at)
        }
        _ => false,
    }
}

/// Whether naming this branch says as much as naming none.
fn implied(at: (&str, &str), versioned: bool) -> bool {
    !versioned && at == ("branch", "master")
}

fn same_at(asked: Option<AskedAt>, locked: Option<(&str, u32)>) -> bool {
    match (asked, locked) {
        (None, None) => true,
        (Some(asked), Some((kind, name))) => {
            asked.kind == kind && (asked.written == name || asked.escaped == name)
        }
        _ => false,
    }
}

const CRATES_IO: [&str; 2] = [
    "https://github.com/rust-lang/crates.io-index",
    "sparse+https://index.crates.io/",
];

/// `application/x-www-form-urlencoded`, for one value.
fn form_encoded(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        match b {
            b'*' | b'-' | b'.' | b'_' => out.push(b.into()),
            b if b.is_ascii_alphanumeric() => out.push(b.into()),
            b' ' => out.push('+'),
            b => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The form in which Cargo compares repositories: without a last `/` and
/// `.git`, and for GitHub in lower case and with `https`.
fn canonical_url(url: &str) -> String {
    #[cfg(test)]
    tests::FORMS_MADE.with(|n| n.set(n.get() + 1));
    let url = url.trim();
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let (user, host) = match host.rsplit_once('@') {
        Some((user, host)) => (Some(user), host),
        None => (None, host),
    };
    let mut scheme = scheme.to_ascii_lowercase();
    let host = host.to_ascii_lowercase();
    let path = path.strip_suffix('/').unwrap_or(path);
    let mut path = path.to_string();
    if host == "github.com" {
        scheme = "https".into();
        path = path.to_lowercase();
    }
    let path = path.strip_suffix(".git").unwrap_or(&path);
    let user = user.map(|u| format!("{u}@")).unwrap_or_default();
    format!("{scheme}://{user}{host}/{path}")
}
