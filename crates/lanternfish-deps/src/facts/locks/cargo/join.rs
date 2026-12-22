//! Which entry of a `Cargo.lock` each module of a snapshot starts from, and
//! whether its `Cargo.toml` still agrees with it.

use super::super::join::{NOT_COMPARED, Place, Ranges, STALE, before_comparing};
use super::super::{LockModule, LockOccurrence, LockStart, StartKind, StartsState};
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
    /// A folder.
    Path,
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
        /// `None` when `[patch]` or `[replace]` names the crate: it can then
        /// come from anywhere.
        from: Option<From<'m>>,
        /// Whether it is asked for in a registry that is only named.
        named: bool,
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

/// A module that a lockfile is in force for.
#[derive(Debug)]
pub(crate) struct Manifest<'m> {
    pub(crate) module: ModuleIdx,
    /// `None` for a workspace that is no package.
    pub(crate) package: Option<&'m str>,
    /// `None` when it is not stated.
    pub(crate) version: Option<&'m str>,
    /// Whether the manifest was read in full.
    pub(crate) in_full: bool,
    /// Whether it is sure that this lockfile is the one in force.
    pub(crate) in_force: bool,
    pub(crate) declared: Vec<Declared<'m>>,
}

/// Read a lockfile and join it with the modules it is in force for.
pub(crate) fn occurrence(
    file: &SourceFile,
    manifests: &[Manifest<'_>],
    limits: &Limits,
    caps: &LockCaps,
) -> LockOccurrence {
    let (graph, modules) = read_beside(&file.bytes, limits, caps, |graph, beside| {
        let mut lookup = beside.map(|b| Lookup::new(graph, b, manifests, caps));
        manifests
            .iter()
            .map(|m| start(m, lookup.as_mut()))
            .collect()
    });
    let mut o = LockOccurrence::read(file.path.clone(), file.blob_oid.clone(), graph);
    o.modules = modules;
    o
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
    /// Local entries by name.
    local: HashMap<&'g str, Vec<u32>>,
    /// The names that more than one module has. Cargo refuses two members
    /// with one name, so one of them is no member, and the lockfile does not
    /// say which.
    shared: HashSet<String>,
    /// The names of the entries as numbers.
    names: HashMap<&'g str, u32>,
    /// Those of the declarations; `None` for one that no entry has.
    declared: HashMap<Place<'g>, Option<u32>>,
    /// The children of each local entry, by the number of their name.
    children: HashMap<(u32, u32), Vec<u32>>,
}

impl<'g> Lookup<'g> {
    fn new(
        graph: &'g LockGraph,
        beside: &'g Beside<'g>,
        manifests: &[Manifest<'_>],
        caps: &'g LockCaps,
    ) -> Self {
        let mut names = HashSet::new();
        let shared = manifests
            .iter()
            .filter_map(|m| Some(normalize_name(Ecosystem::Cargo, m.package?)))
            .filter(|name| !names.insert(name.clone()))
            .collect();
        let mut local: HashMap<&str, Vec<u32>> = HashMap::new();
        for (n, e) in graph.entries.iter().enumerate() {
            if e.source == EntrySource::Local {
                local.entry(&e.name).or_default().push(n as u32);
            }
        }
        let mut names: HashMap<&str, u32> = HashMap::new();
        for e in &graph.entries {
            let next = names.len() as u32;
            names.entry(&e.name).or_insert(next);
        }
        let mut children: HashMap<(u32, u32), Vec<u32>> = HashMap::new();
        for e in &graph.edges {
            let entry = |n: u32| graph.entries.get(n as usize);
            if let (Some(parent), Some(child)) = (entry(e.parent), entry(e.child)) {
                if parent.source == EntrySource::Local
                    && let Some(name) = names.get(child.name.as_str())
                {
                    children.entry((e.parent, *name)).or_default().push(e.child);
                }
            }
        }
        let declared: usize = manifests.iter().map(|m| m.declared.len()).sum();
        let size = declared + graph.entries.len();
        let mut texts = Texts::default();
        let crates_io = CRATES_IO.map(|url| texts.number(url, Form::Index));
        let sources = beside
            .sources
            .iter()
            .map(|s| Some(source(&mut texts, (*s)?, beside.versioned)))
            .collect();
        Lookup {
            graph,
            caps,
            texts,
            ranges: Ranges::new(Ecosystem::Cargo, size, caps),
            crates_io,
            versioned: beside.versioned,
            sources,
            local,
            shared,
            names,
            declared: HashMap::new(),
            children,
        }
    }

    /// The module's own entry. If its version is not the manifest's but no
    /// other package has the name, only that number is out of date: Cargo
    /// changes it without looking for other packages.
    fn own(&self, m: &Manifest<'_>) -> Option<u32> {
        let name = normalize_name(Ecosystem::Cargo, m.package?);
        if self.shared.contains(&name) {
            return None;
        }
        let all = self.local.get(name.as_str())?;
        if all.len() > self.caps.candidates {
            return None;
        }
        let version = |n: &&u32| {
            let e = self.graph.entries.get(**n as usize);
            e.is_some_and(|e| m.version == Some(e.version.as_str()))
        };
        match (all.iter().find(version), all.as_slice()) {
            (Some(n), _) => Some(*n),
            (None, [n]) => Some(*n),
            _ => None,
        }
    }

    /// Cargo merges the sections of a manifest, but lists a crate once per
    /// version. So a declaration agrees if one of them is what it asks for.
    fn compare(&mut self, own: u32, d: &Declared<'g>) -> StartsState {
        let (range, from, named) = match d.wants {
            Wants::Crate { range, from, named } => (range, from, named),
            Wants::Unclear => return NOT_COMPARED,
            Wants::Nothing => return STALE,
        };
        if self.graph.status().edges_state() == LockState::NotRead {
            return NOT_COMPARED;
        }
        let name = match self.declared.get(&Place(d.name)) {
            Some(known) => *known,
            None => {
                let name = self.names.get(compared_name(d.name).as_str()).copied();
                self.declared.insert(Place(d.name), name);
                name
            }
        };
        let mut state = STALE;
        let listed = name.and_then(|name| self.children.get(&(own, name)));
        let listed = listed.map_or(&[][..], Vec::as_slice);
        if listed.len() > self.caps.candidates {
            return NOT_COMPARED;
        }
        let from = from.map(|from| asked(&mut self.texts, from, self.versioned));
        for n in listed {
            let n = *n as usize;
            let (Some(e), Some(source)) = (self.graph.entries.get(n), self.sources.get(n)) else {
                continue;
            };
            let same_source = from.is_none_or(|from| match (from, source) {
                (Asked::Path, _) => e.source == EntrySource::Local,
                // The address of a folder is none of a registry.
                (Asked::CratesIo | Asked::Named | Asked::Index(_), _)
                    if e.source != EntrySource::Registry =>
                {
                    false
                }
                (Asked::CratesIo, Some(Source::Index(n))) => self.crates_io.contains(n),
                (Asked::Named, Some(Source::Index(n))) => !self.crates_io.contains(n),
                (Asked::Index(index), Some(Source::Index(n))) => index == *n,
                (Asked::Git(repository, at), Some(Source::Git(n, locked_at))) => {
                    repository == *n && same_at(at, *locked_at)
                }
                _ => false,
            });
            if !same_source {
                continue;
            }
            let fits = match (range, from) {
                (None, _) | (_, Some(Asked::Path)) => Some(true),
                (Some(range), _) => self.ranges.satisfied(range, &e.version),
            };
            match fits {
                // Whether that is the registry is not known.
                Some(true) if named && e.source == EntrySource::Registry => state = NOT_COMPARED,
                Some(true) => return StartsState::Read,
                Some(false) => {}
                None => state = NOT_COMPARED,
            }
        }
        state
    }
}

/// A declared name in the form in which names are compared.
pub(crate) fn compared_name(name: &str) -> String {
    #[cfg(test)]
    tests::NAMES_READ.with(|n| n.set(n.get() + 1));
    normalize_name(Ecosystem::Cargo, name)
}

fn start<'g>(m: &Manifest<'g>, lookup: Option<&mut Lookup<'g>>) -> LockModule {
    let mut out = LockModule {
        module: m.module,
        state: before_comparing(m.in_full, !m.declared.is_empty(), lookup.is_some()),
        starts: Vec::new(),
    };
    if !m.in_force {
        // Another lockfile can be, so that this one lacks something, or has
        // it, says nothing.
        out.state = out.state.first(NOT_COMPARED);
    }
    let Some(lookup) = lookup else {
        return out;
    };
    let own = lookup.own(m);
    if !m.in_force {
        out.starts.extend(own.map(|entry| LockStart {
            entry,
            kind: StartKind::Own,
        }));
        return out;
    }
    match own {
        Some(own) => {
            out.starts.push(LockStart {
                entry: own,
                kind: StartKind::Own,
            });
            for d in &m.declared {
                out.state = out.state.first(lookup.compare(own, d));
            }
        }
        None if m.declared.is_empty() => {}
        None => out.state = out.state.first(StartsState::NoOwnEntry),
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
        From::Path => Asked::Path,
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
