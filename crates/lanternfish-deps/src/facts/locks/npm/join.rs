//! Which entries of a `package-lock.json` the modules of a snapshot start
//! from, and whether what is declared still agrees with it.
//!
//! # What must hold for `read`
//!
//! The lockfile is one tree for all packages of the repository that it holds.
//! A change in one of them can add a package below another one, or move it to
//! another version. So a module is read only if **every** `package.json` that
//! decides on the content of the lockfile was read in full and agrees with
//! it: that of the root, of each member of the workspace, of each folder that
//! a `file:` address leads to, also outside the root and through others, and
//! the `overrides` of the root. The entry of such a package has to repeat
//! what the package declares, all of it and nothing else, and the lockfile
//! has to have what that asks for. Whatever is not proven gives `partial`
//! with a reason. Only a module that declares nothing is read whatever the
//! others say: it has nothing indirect.
//!
//! What can decide on the content, by npm's documentation:
//!
//! | Declared | |
//! |---|---|
//! | `dependencies`, `devDependencies`, `optionalDependencies` | compared |
//! | `peerDependencies` | compared; partial for version 1 if one is not installed: only some versions of npm do that |
//! | `peerDependenciesMeta` | compared |
//! | a peer, of any package, that is installed in a version it does not ask for | partial |
//! | a range, `npm:name@range` | compared with the version locked, if the text has changed |
//! | a tag | compared by its text; partial for version 1, which does not repeat it |
//! | a git or `https:` address | compared by its text |
//! | `file:` to a folder | compared, and its own `package.json`; partial if that was not read, and for version 1 |
//! | `file:` to an archive, or a folder that was installed as a copy | partial: what it holds is not read |
//! | `workspaces` | compared; partial for a glob with `{`, `[`, `(` or a backslash that can name a package below |
//! | a `package.json` above that was not read | partial: it can be the root |
//! | `overrides` of the root | compared: whoever asks for the name has to get what the rule says; partial if that differs and the rule is for some of them only, if it gives another package or an address, or if it is against what a package of the repository asks for |
//! | an override that was taken away | seen by a version that is not in the range asked for |
//! | `overrides` of another package, `resolutions` | npm does not read them |
//! | `name` | compared for members; a folder is found by its path |
//! | `version` | compared where another package of the repository asks for it; partial if one of a registry does |
//! | `bundleDependencies`, `engines`, `os`, `cpu`, `devEngines` for the runtime | do not decide on what a lockfile holds |
//! | `packageManager`, `devEngines.packageManager` | another tool than npm: this lockfile is not in force |
//!
//! `.npmrc` is not read. It can say how peers and folders are installed.

use super::super::join::{NOT_COMPARED, Ranges, STALE, before_comparing};
use super::super::{LockModule, LockOccurrence, LockStart, StartKind, StartsReason, StartsState};
use super::*;
use crate::js::{Spec, classify_spec, is_semver_range};
use crate::model::ModuleIdx;
use crate::parser::{SourceFile, basename};

#[cfg(test)]
mod tests;

/// One declaration of a `package.json`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Declared<'m> {
    /// The section, as an edge from a local package.
    pub(crate) kind: EdgeKind,
    /// The key, which can be an alias.
    pub(crate) name: &'m str,
    /// The range or address as written.
    pub(crate) spec: &'m str,
    /// Whether it is a peer that is marked as optional.
    pub(crate) optional_peer: bool,
}

/// A package of this repository.
#[derive(Debug, Clone)]
pub(crate) struct Package<'m> {
    /// Its folder, relative to that of the lockfile; `""` for the same.
    pub(crate) dir: String,
    pub(crate) name: Option<&'m str>,
    pub(crate) version: Option<&'m str>,
    /// Whether the manifest was read in full.
    pub(crate) in_full: bool,
    pub(crate) declared: Vec<Declared<'m>>,
}

/// A module that a lockfile is in force for: the project in its folder or a
/// member of that workspace.
#[derive(Debug)]
pub(crate) struct Manifest<'m> {
    pub(crate) module: ModuleIdx,
    pub(crate) package: Package<'m>,
    /// Whether it is sure that this lockfile is the one in force.
    pub(crate) in_force: bool,
}

/// One rule of `overrides`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Override {
    /// The name asked for.
    pub(crate) name: String,
    /// What it gives instead. `None`: that is not clear.
    pub(crate) spec: Option<String>,
    /// Whether it is for all who ask for the name.
    pub(crate) for_all: bool,
    /// The name of the package below which it holds, if there is one.
    pub(crate) below: Option<String>,
}

/// What else decides on what a lockfile holds.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Rest<'m> {
    pub(crate) overrides: &'m [Override],
    /// Whether the members of the workspace are known.
    pub(crate) members_known: bool,
}

/// Read a lockfile and join it with the modules it is in force for. `other`
/// gives the package in another folder, relative to that of the lockfile;
/// `None` if there is none that was read.
pub(crate) fn occurrence<'m>(
    file: &SourceFile,
    manifests: &[Manifest<'m>],
    rest: Rest<'m>,
    other: impl Fn(&str) -> Option<Package<'m>>,
    limits: &Limits,
    caps: &LockCaps,
) -> LockOccurrence {
    let (graph, modules) = read_beside(&file.bytes, limits, caps, |graph, beside| {
        let Some(beside) = beside else {
            return manifests.iter().map(not_read).collect();
        };
        let mut packages: Vec<Package<'m>> = manifests.iter().map(|m| m.package.clone()).collect();
        let known: HashSet<&str> = packages.iter().map(|p| p.dir.as_str()).collect();
        let mut keys: Vec<&str> = beside.own.values().map(|o| o.key).collect();
        keys.sort_unstable();
        keys.retain(|k| !known.contains(k));
        let mut state = match rest.members_known {
            true => StartsState::Read,
            false => NOT_COMPARED,
        };
        // Of one that was not read, [`Join::edges`] says so.
        packages.extend(keys.into_iter().filter_map(other));
        let declared: usize = packages.iter().map(|p| p.declared.len()).sum();
        let size = declared + graph.entries.len() + beside.asked.len();
        let entries: Vec<Option<u32>> = packages.iter().map(|p| entry(beside, p)).collect();
        let by_entry = entries.iter().zip(&packages);
        let paths = |p: &Package<'_>| -> Vec<String> {
            let declared = p.declared.iter();
            declared
                .filter_map(|d| match classify_spec(d.spec.trim()) {
                    Spec::Path(_, path) => Some(led_to(&p.dir, path)),
                    _ => None,
                })
                .collect()
        };
        let mut join = Join {
            graph,
            members: by_entry.filter_map(|(n, p)| Some(((*n)?, p))).collect(),
            linked: packages.iter().flat_map(paths).collect(),
            entries,
            packages: &packages,
            beside,
            ranges: Ranges::new(Ecosystem::Npm, size, caps),
            caps,
        };
        let mut found: Vec<LockModule> = Vec::new();
        for (i, p) in packages.iter().enumerate() {
            let m = manifests.get(i);
            let module = join.package(i, m.map_or(ModuleIdx(0), |m| m.module));
            if m.is_some_and(|m| !m.in_force) {
                // It may be a member or not.
                state = state.first(NOT_COMPARED);
                found.push(module);
                continue;
            }
            state = state.first(match module.state {
                // It says nothing of a package in another folder.
                _ if !p.dir.is_empty() && join.beside.written.is_some() => NOT_COMPARED,
                StartsState::Read => StartsState::Read,
                StartsState::NoOwnEntry | StartsState::Partial(StartsReason::StaleLockfile) => {
                    STALE
                }
                _ => NOT_COMPARED,
            });
            state = state.first(join.place(i, i < manifests.len(), rest.members_known));
            if m.is_some() {
                found.push(module);
            }
        }
        state = state.first(join.edges(rest.overrides));
        for (out, m) in found.iter_mut().zip(manifests) {
            if !m.in_force {
                out.state = before_comparing(m.package.in_full, false, true).first(NOT_COMPARED);
                out.starts.clear();
            } else if !m.package.declared.is_empty() {
                out.state = out.state.first(state);
            }
        }
        found
    });
    let mut o = LockOccurrence::read(file.path.clone(), file.blob_oid.clone(), graph);
    o.modules = modules;
    o
}

/// A module of a lockfile whose entries were not read.
fn not_read(m: &Manifest<'_>) -> LockModule {
    let declares = !m.package.declared.is_empty();
    let state = before_comparing(m.package.in_full, declares, false);
    LockModule {
        module: m.module,
        state: match m.in_force {
            true => state,
            false => state.first(NOT_COMPARED),
        },
        starts: Vec::new(),
    }
}

/// The entry of a package of this repository.
fn entry(beside: &Beside<'_>, p: &Package<'_>) -> Option<u32> {
    match beside.places.slot(beside.places.find(&p.dir)?) {
        Slot::Entry(n) => Some(n),
        _ => None,
    }
}

struct Join<'t, 'b> {
    graph: &'t LockGraph,
    beside: &'t mut Beside<'b>,
    /// All packages of this repository that the lockfile holds or should.
    packages: &'t [Package<'t>],
    /// The entry of each.
    entries: Vec<Option<u32>>,
    /// The packages by their entry.
    members: Members<'t>,
    /// The folders that a declaration leads to by their path, relative to
    /// that of the lockfile.
    linked: HashSet<String>,
    ranges: Ranges<'t>,
    caps: &'t LockCaps,
}

/// The packages of this repository by their entry in the lockfile, as their
/// own manifests are now.
type Members<'m> = HashMap<u32, &'m Package<'m>>;

impl<'t, 'b> Join<'t, 'b> {
    /// What package `i` says by itself.
    fn package(&mut self, i: usize, module: ModuleIdx) -> LockModule {
        let p = &self.packages[i];
        let mut out = LockModule {
            module,
            state: before_comparing(p.in_full, !p.declared.is_empty(), true),
            starts: Vec::new(),
        };
        let (graph, ranges, caps) = (self.graph, &mut self.ranges, self.caps);
        if self.beside.written.is_some() {
            nested(p, graph, self.beside, ranges, caps, &mut out);
        } else {
            listed(p, graph, self.beside, &self.members, ranges, caps, &mut out);
        }
        out
    }

    /// Whether package `i` is where the lockfile has it, under its name.
    fn place(&self, i: usize, is_module: bool, members_known: bool) -> StartsState {
        let p = &self.packages[i];
        if self.beside.written.is_some() || p.dir.is_empty() {
            return StartsState::Read;
        }
        let name = p.name.unwrap_or_else(|| basename(&p.dir));
        let Some(n) = self.entries[i] else {
            // A new member, which can take the place of another package.
            return STALE;
        };
        if !is_module && members_known && !self.linked.contains(&p.dir) {
            // A member that is none any more.
            return STALE;
        }
        if !is_module {
            // A folder is found by its path, whatever its name.
            return StartsState::Read;
        }
        let entry = self.graph.entries.get(n as usize);
        let locked = entry.map_or("", |e| e.name.as_str());
        let locked = if locked.is_empty() {
            basename(&p.dir)
        } else {
            locked
        };
        if normalize_name(Ecosystem::Npm, name) == normalize_name(Ecosystem::Npm, locked) {
            StartsState::Read
        } else {
            STALE
        }
    }

    /// What the dependencies of all entries say: of the packages that were
    /// not read, and of the overrides.
    fn edges(&mut self, overrides: &'t [Override]) -> StartsState {
        let mut state = StartsState::Read;
        let is_own = |n: u32| self.members.contains_key(&n);
        for (n, e) in self.graph.entries.iter().enumerate() {
            // An archive or a copy of a folder, or in version 1 a folder.
            if e.source == EntrySource::Local && !is_own(n as u32) {
                state = NOT_COMPARED;
            }
        }
        let mut by_name: HashMap<&str, Vec<&Override>> = HashMap::new();
        let mut asked_for: HashSet<&str> = HashSet::new();
        asked_for.extend(self.beside.asked.iter().map(|a| a.name));
        for rule in overrides {
            let holds = |name: &String| {
                asked_for.contains(name.as_str())
                    || self.members.values().any(|p| p.name == Some(name))
            };
            // Below a package that is not there it says nothing.
            if rule.below.as_ref().is_none_or(holds) {
                by_name.entry(&rule.name).or_default().push(rule);
            }
        }
        // Another dependency of the same name decides for a peer.
        let mut decided: HashSet<(u32, &str)> = HashSet::new();
        for a in &self.beside.asked {
            if !matches!(a.kind, EdgeKind::Peer | EdgeKind::OptionalPeer) {
                decided.insert((a.parent, a.name));
            }
        }
        for a in &self.beside.asked {
            if matches!(a.kind, EdgeKind::Peer | EdgeKind::OptionalPeer)
                && decided.contains(&(a.parent, a.name))
            {
                continue;
            }
            let entry = |n: u32| self.graph.entries.get(n as usize);
            let (Some(child), Some(parent)) = (entry(a.child), entry(a.parent)) else {
                continue;
            };
            if let (Some(p), false) = (self.members.get(&a.child), is_own(a.parent)) {
                // It takes the member only if its version is what it asks for.
                if p.version.unwrap_or_default() != child.version {
                    state = state.first(NOT_COMPARED);
                }
            }
            let rules = by_name.get(a.name).map_or(&[][..], Vec::as_slice);
            if rules.len() > self.caps.candidates {
                state = state.first(NOT_COMPARED);
                continue;
            }
            for rule in rules {
                let fit = match &rule.spec {
                    // Another package in its place. npm does not always find
                    // it again when it reads the lockfile.
                    Some(spec) if spec.trim().starts_with("npm:") => Fit::Unknown,
                    None => Fit::Unknown,
                    Some(spec) => fit(a.name, spec, child, &mut self.ranges),
                };
                state = state.first(match fit {
                    Fit::Inside => StartsState::Read,
                    Fit::Outside if rule.for_all && parent.source != EntrySource::Local => STALE,
                    _ => NOT_COMPARED,
                });
            }
            if a.bundled || child.source != EntrySource::Registry {
                continue;
            }
            if !matches!(fit(a.name, a.spec, child, &mut self.ranges), Fit::Outside) {
                continue;
            }
            // It is not what is asked for, and when npm reads the lockfile it
            // looks for what is.
            state = state.first(match a.kind {
                // It can be told to leave peers alone.
                EdgeKind::Peer | EdgeKind::OptionalPeer => NOT_COMPARED,
                // An override that is gone put it there.
                _ if rules.is_empty() => STALE,
                // npm does not apply them again to the packages of the
                // repository.
                _ if parent.source == EntrySource::Local => NOT_COMPARED,
                _ => StartsState::Read,
            });
        }
        state
    }
}

/// How an entry lies to what is asked for, if that is a range.
fn fit<'t>(name: &str, spec: &'t str, e: &'t LockEntry, ranges: &mut Ranges<'t>) -> Fit {
    let (name, range) = match classify_spec(spec.trim()) {
        Spec::Range(range) => (name, range),
        Spec::Alias(name, range) => (name, range),
        _ => return Fit::Unknown,
    };
    match e.source {
        EntrySource::Registry if same_name(name, e) => in_range(ranges, range, &e.version),
        EntrySource::Registry => Fit::Outside,
        _ => Fit::Unknown,
    }
}

/// Where a path leads from a folder, both relative to that of the lockfile.
fn led_to(dir: &str, path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in dir.split('/').chain(path.trim().split('/')) {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|p| *p != "..") => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

/// The names that each kind of declaration has.
fn names<'m>(m: &Package<'m>, of: impl Fn(EdgeKind) -> bool) -> HashSet<&'m str> {
    m.declared
        .iter()
        .filter(|d| of(d.kind))
        .map(|d| d.name)
        .collect()
}

/// Whether another declaration of the same name decides instead: npm takes
/// an optional one before a normal one, and any other before a peer.
struct Decided<'m> {
    optional: HashSet<&'m str>,
    not_peer: HashSet<&'m str>,
}

impl<'m> Decided<'m> {
    fn of(m: &Package<'m>) -> Self {
        Decided {
            optional: names(m, |k| k == EdgeKind::Optional),
            not_peer: names(m, |k| k != EdgeKind::Peer),
        }
    }

    fn elsewhere(&self, d: &Declared<'_>) -> bool {
        match d.kind {
            EdgeKind::Normal => self.optional.contains(d.name),
            EdgeKind::Peer => self.not_peer.contains(d.name),
            _ => false,
        }
    }
}

// ------------------------------------------------------ versions 2 and 3

/// The module has an entry, which repeats the sections of its manifest.
fn listed<'t>(
    m: &Package<'t>,
    graph: &'t LockGraph,
    beside: &mut Beside<'_>,
    members: &Members<'t>,
    ranges: &mut Ranges<'t>,
    caps: &LockCaps,
    out: &mut LockModule,
) {
    let folder = beside.places.find(&m.dir);
    let own = folder.and_then(|f| match beside.places.slot(f) {
        Slot::Entry(n) => Some((f, n, beside.own.get(&f)?.fields)),
        _ => None,
    });
    let Some((folder, n, fields)) = own else {
        if !m.declared.is_empty() {
            out.state = out.state.first(StartsState::NoOwnEntry);
        }
        return;
    };
    out.starts.push(LockStart {
        entry: n,
        kind: StartKind::Own,
    });
    let mut sections: HashMap<EdgeKind, HashMap<&str, &str>> = HashMap::new();
    for (key, kind) in SECTIONS {
        if let Some(Value::Object(o)) = fields.get(key) {
            let texts = o.members.iter().filter_map(|d| match &d.value {
                Value::Text(spec) => Some((d.key.as_ref(), spec.as_ref())),
                _ => None,
            });
            sections.insert(kind, texts.collect());
        }
    }
    let mut were_optional: HashSet<&str> = HashSet::new();
    if let Some(Value::Object(metas)) = fields.get("peerDependenciesMeta") {
        let marked = metas.members.iter().filter(|m| match &m.value {
            Value::Object(meta) => truth(meta, "optional") == Some(true),
            _ => false,
        });
        were_optional.extend(marked.map(|m| m.key.as_ref()));
    }
    let was_optional = |name: &str| were_optional.contains(name);
    // What is listed and not declared any more leads to packages that npm
    // would take away.
    let declared: HashSet<(EdgeKind, &str)> = m.declared.iter().map(|d| (d.kind, d.name)).collect();
    let is_gone = |(kind, names): (&EdgeKind, &HashMap<&str, &str>)| {
        names.keys().any(|name| !declared.contains(&(*kind, *name)))
    };
    if sections.iter().any(is_gone) {
        out.state = out.state.first(STALE);
    }
    let is_outside = m.dir == ".." || m.dir.starts_with("../");
    let decided = Decided::of(m);
    for d in &m.declared {
        if decided.elsewhere(d) {
            continue;
        }
        let Some(locked) = sections.get(&d.kind).and_then(|s| s.get(d.name)) else {
            out.state = out.state.first(STALE);
            continue;
        };
        let found = match beside.places.walk(folder, d.name, caps) {
            Landing::At(Slot::Entry(n)) => graph.entries.get(n as usize).map(|e| (n, e)),
            Landing::At(_) | Landing::Nowhere => None,
            Landing::TooDeep | Landing::OutOfLookups => {
                out.state = out.state.first(NOT_COMPARED);
                continue;
            }
        };
        if d.optional_peer && found.is_some() && !was_optional(d.name) {
            // npm takes it away if nothing else needs it.
            out.state = out.state.first(STALE);
            continue;
        }
        let state = match found {
            // It was not asked for by its path, so the workspace has it.
            Some((n, e))
                if e.source == EntrySource::Local
                    && !matches!(classify_spec(locked.trim()), Spec::Path(..)) =>
            {
                let member = members.get(&n).copied();
                on_member(d, locked, e, member, m.dir.is_empty(), ranges)
            }
            // The same text: whatever npm took for it then, it takes now.
            Some(_) if *locked == d.spec => StartsState::Read,
            Some((_, e)) => moved(d, e, ranges),
            // npm installs nothing for a folder outside the project.
            None if is_outside && *locked == d.spec => StartsState::Read,
            // npm may have been told not to install peers. But one that was
            // left out as optional and no longer is one was not.
            None if d.kind == EdgeKind::Peer
                && *locked == d.spec
                && (d.optional_peer || !was_optional(d.name)) =>
            {
                StartsState::Read
            }
            None => STALE,
        };
        out.state = out.state.first(state);
    }
}

/// A declaration whose text is not the one the lockfile repeats. It agrees
/// only if what is installed is what the new text asks for as well.
fn moved<'t>(d: &Declared<'t>, e: &'t LockEntry, ranges: &mut Ranges<'t>) -> StartsState {
    let (name, range) = match classify_spec(d.spec.trim()) {
        Spec::Range(range) => (d.name, range),
        Spec::Alias(name, range) => (name, range),
        // An address, and not the one that was locked.
        _ => return STALE,
    };
    match e.source {
        EntrySource::Registry if same_name(name, e) => match in_range(ranges, range, &e.version) {
            // A tag: it says nothing of a version, and it is new.
            Fit::Tag | Fit::Outside => STALE,
            Fit::Inside => StartsState::Read,
            Fit::Unknown => NOT_COMPARED,
        },
        _ => STALE,
    }
}

/// A declaration that leads to a member of the workspace. npm takes the
/// member only if its version and name are what is asked for, and a package
/// of the registry otherwise. That goes by the member's own manifest: a
/// release raises a member and its users together, and the lockfile can
/// still have the old version.
fn on_member<'t>(
    d: &Declared<'t>,
    locked: &str,
    e: &LockEntry,
    member: Option<&Package<'t>>,
    by_root: bool,
    ranges: &mut Ranges<'t>,
) -> StartsState {
    let Some(member) = member else {
        return NOT_COMPARED;
    };
    // One without a name is found by the name of its folder.
    let own_name = member.name.unwrap_or(d.name);
    if own_name != d.name {
        return STALE;
    }
    // The root has every member, whatever it declares under that name.
    let same_text = locked == d.spec;
    let same_version = member.version.unwrap_or_default() == e.version;
    if by_root || (same_text && same_version) {
        return StartsState::Read;
    }
    let (name, range) = match classify_spec(d.spec.trim()) {
        Spec::Range(range) => (d.name, range),
        Spec::Alias(name, range) => (name, range),
        _ if same_text => return StartsState::Read,
        _ => return STALE,
    };
    if name != own_name {
        return STALE;
    }
    match in_range(ranges, range, member.version.unwrap_or_default()) {
        Fit::Inside => StartsState::Read,
        Fit::Tag if same_text => StartsState::Read,
        Fit::Tag | Fit::Outside => STALE,
        Fit::Unknown => NOT_COMPARED,
    }
}

// -------------------------------------------------------------- version 1

/// The file does not list what the project needs. Each declaration has to
/// be found among the packages at the top, and be what is installed there.
fn nested<'t>(
    m: &Package<'t>,
    graph: &'t LockGraph,
    beside: &mut Beside<'_>,
    ranges: &mut Ranges<'t>,
    caps: &LockCaps,
    out: &mut LockModule,
) {
    let decided = Decided::of(m);
    for d in &m.declared {
        if d.optional_peer || decided.elsewhere(d) {
            continue;
        }
        // The file is about the project in its folder and no other one.
        let landing = if m.dir.is_empty() {
            beside.places.walk(ROOT, d.name, caps)
        } else {
            Landing::Nowhere
        };
        let n = match landing {
            Landing::At(Slot::Entry(n)) => n,
            Landing::At(_) | Landing::Nowhere => {
                out.state = out.state.first(match d.kind {
                    // npm of that time installs none, a later one does.
                    EdgeKind::Peer => NOT_COMPARED,
                    _ => STALE,
                });
                continue;
            }
            Landing::TooDeep | Landing::OutOfLookups => {
                out.state = out.state.first(NOT_COMPARED);
                continue;
            }
        };
        out.starts.push(LockStart {
            entry: n,
            kind: StartKind::Direct(d.kind),
        });
        let written = beside.written.as_ref().and_then(|w| w.get(n as usize));
        let state = match (graph.entries.get(n as usize), written) {
            (Some(e), Some((version, from))) => installed(d, e, version, *from, ranges),
            _ => NOT_COMPARED,
        };
        out.state = out.state.first(state);
    }
}

/// Whether a version 1 entry, with its `version` and `from`, is what a
/// declaration asks for.
fn installed<'t>(
    d: &Declared<'t>,
    e: &'t LockEntry,
    version: &str,
    from: Option<&str>,
    ranges: &mut Ranges<'t>,
) -> StartsState {
    let agrees = |yes: bool| if yes { StartsState::Read } else { STALE };
    let spec = d.spec.trim();
    let (name, range) = match classify_spec(spec) {
        Spec::Range(range) => (d.name, range),
        Spec::Alias(name, range) => (name, range),
        Spec::Url(url) => return agrees(url == version),
        Spec::Path(_, path) => {
            return agrees(
                version
                    .strip_prefix("file:")
                    .is_some_and(|locked| plain_path(locked) == plain_path(path)),
            );
        }
        Spec::Git(_) if e.source != EntrySource::Git => return STALE,
        Spec::Git(_) => {
            return match from {
                None => NOT_COMPARED,
                Some(from) => {
                    let bare = from
                        .strip_prefix(d.name)
                        .and_then(|f| f.strip_prefix('@'))
                        .unwrap_or(from);
                    agrees(same_repository(spec, bare))
                }
            };
        }
        // Not npm's.
        Spec::Workspace(_) | Spec::Catalog(_) | Spec::Other(_) => return NOT_COMPARED,
    };
    if e.source != EntrySource::Registry || !same_name(name, e) {
        return STALE;
    }
    match in_range(ranges, range, &e.version) {
        Fit::Inside => StartsState::Read,
        Fit::Outside => STALE,
        // A version 1 file does not say which tag was asked for.
        Fit::Tag | Fit::Unknown => NOT_COMPARED,
    }
}

/// Whether two git addresses are the same one, with the same `#...`. npm
/// writes `owner/name` out as `github:owner/name`, and adds a `.git`.
fn same_repository(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let at = |s: &str| s.split_once('#').map(|(_, at)| at.to_string());
    // The general form leaves out the port.
    let has_port = |s: &str| {
        let rest = s.split_once("://").map_or(s, |(_, r)| r);
        let host = rest.split('/').next().unwrap_or(rest);
        host.rsplit_once(':')
            .is_some_and(|(_, p)| !p.is_empty() && p.bytes().all(|c| c.is_ascii_digit()))
    };
    match (classify_spec(a), classify_spec(b)) {
        (Spec::Git(x), Spec::Git(y)) => x == y && at(a) == at(b) && !has_port(a) && !has_port(b),
        _ => false,
    }
}

/// Whether a path is absolute, and its parts without those that say nothing.
fn plain_path(path: &str) -> (bool, Vec<&str>) {
    let path = path.trim();
    let parts = path.split('/').filter(|p| !matches!(*p, "" | "."));
    (path.starts_with('/'), parts.collect())
}

// ------------------------------------------------------------------ both

const SECTIONS: [(&str, EdgeKind); 4] = [
    ("dependencies", EdgeKind::Normal),
    ("optionalDependencies", EdgeKind::Optional),
    ("peerDependencies", EdgeKind::Peer),
    ("devDependencies", EdgeKind::Dev),
];

fn same_name(name: &str, e: &LockEntry) -> bool {
    normalize_name(Ecosystem::Npm, name) == e.name
}

/// How a locked version lies to a range.
enum Fit {
    Inside,
    Outside,
    /// The text is a tag, like `latest`.
    Tag,
    /// A range or a version that our reader of ranges does not take.
    Unknown,
}

fn in_range<'t>(ranges: &mut Ranges<'t>, range: &'t str, version: &'t str) -> Fit {
    if matches!(range.trim(), "" | "*" | "x" | "X") {
        // Also a pre-release, if there is nothing else.
        return Fit::Inside;
    }
    match ranges.satisfied(range, version) {
        _ if !is_semver_range(range) => Fit::Tag,
        Some(true) => Fit::Inside,
        Some(false) => Fit::Outside,
        None => Fit::Unknown,
    }
}
