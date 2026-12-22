//! Which entry of a `Cargo.lock` each module of a snapshot starts from, and
//! whether its `Cargo.toml` still agrees with it.

use super::super::join::{NOT_COMPARED, STALE, before_comparing, satisfies};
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
    /// Another one by its name. A lockfile has only addresses, so all that
    /// can be said is that it is not crates.io.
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
    pub(crate) version: Option<String>,
    /// Whether the manifest was read in full.
    pub(crate) in_full: bool,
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
        let lookup = beside.map(|b| Lookup::new(graph, b, manifests, caps));
        manifests
            .iter()
            .map(|m| start(m, lookup.as_ref()))
            .collect()
    });
    let mut o = LockOccurrence::read(file.path.clone(), file.blob_oid.clone(), graph);
    o.modules = modules;
    o
}

/// What of a lockfile the modules are looked up in.
struct Lookup<'g> {
    graph: &'g LockGraph,
    beside: &'g Beside<'g>,
    caps: &'g LockCaps,
    /// Local entries by name.
    local: HashMap<&'g str, Vec<u32>>,
    /// The names that more than one module has. Cargo refuses two members
    /// with one name, so one of them is no member, and the lockfile does not
    /// say which.
    shared: HashSet<String>,
    /// The children of each local entry, by name.
    children: HashMap<(u32, &'g str), Vec<u32>>,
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
        let mut children: HashMap<(u32, &str), Vec<u32>> = HashMap::new();
        for e in &graph.edges {
            let entry = |n: u32| graph.entries.get(n as usize);
            if let (Some(parent), Some(child)) = (entry(e.parent), entry(e.child)) {
                if parent.source == EntrySource::Local {
                    let of = children.entry((e.parent, child.name.as_str())).or_default();
                    of.push(e.child);
                }
            }
        }
        Lookup {
            graph,
            beside,
            caps,
            local,
            shared,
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
            e.is_some_and(|e| m.version.as_deref() == Some(e.version.as_str()))
        };
        match (all.iter().find(version), all.as_slice()) {
            (Some(n), _) => Some(*n),
            (None, [n]) => Some(*n),
            _ => None,
        }
    }

    /// Cargo merges the sections of a manifest, but lists a crate once per
    /// version. So a declaration agrees if one of them is what it asks for.
    fn compare(&self, own: u32, d: &Declared<'_>) -> StartsState {
        let (range, from) = match d.wants {
            Wants::Crate { range, from } => (range, from),
            Wants::Unclear => return NOT_COMPARED,
            Wants::Nothing => return STALE,
        };
        if self.graph.status().edges_state() == LockState::NotRead {
            return NOT_COMPARED;
        }
        let name = normalize_name(Ecosystem::Cargo, d.name);
        let mut state = STALE;
        let listed = self.children.get(&(own, name.as_str()));
        let listed = listed.map_or(&[][..], Vec::as_slice);
        if listed.len() > self.caps.candidates {
            return NOT_COMPARED;
        }
        for n in listed {
            let n = *n as usize;
            let (Some(e), Some(source)) = (self.graph.entries.get(n), self.beside.sources.get(n))
            else {
                continue;
            };
            let same_source = from.is_none_or(|from| match from {
                From::Registry(index) => {
                    e.source == EntrySource::Registry
                        && source.is_some_and(|s| same_index(index, s))
                }
                From::Path => e.source == EntrySource::Local,
                From::Git { url, at } => {
                    source.is_some_and(|s| same_git(url, at, s, self.beside.versioned))
                }
            });
            if !same_source {
                continue;
            }
            let fits = match (range, from) {
                (None, _) | (_, Some(From::Path)) => Some(true),
                (Some(range), _) => satisfies(Ecosystem::Cargo, range, &e.version),
            };
            match fits {
                Some(true) => return StartsState::Read,
                Some(false) => {}
                None => state = NOT_COMPARED,
            }
        }
        state
    }
}

fn start(m: &Manifest<'_>, lookup: Option<&Lookup<'_>>) -> LockModule {
    let mut out = LockModule {
        module: m.module,
        state: before_comparing(m.in_full, !m.declared.is_empty(), lookup.is_some()),
        starts: Vec::new(),
    };
    let Some(lookup) = lookup else {
        return out;
    };
    match lookup.own(m) {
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

/// Whether `source` of an entry is this registry. Cargo writes the registry
/// that was asked for, also when it is replaced by another one.
fn same_index(index: Index<'_>, source: &str) -> bool {
    // Only the older kind of address has a mark that is not part of it.
    let plain = |s: &str| canonical_url(s.strip_prefix("registry+").unwrap_or(s));
    let locked = plain(source);
    let crates_io = CRATES_IO.iter().any(|url| plain(url) == locked);
    match index {
        Index::CratesIo => crates_io,
        Index::Named => !crates_io,
        Index::At(url) => plain(url) == locked,
    }
}

const CRATES_IO: [&str; 2] = [
    "https://github.com/rust-lang/crates.io-index",
    "sparse+https://index.crates.io/",
];

/// Whether `source` of an entry is this repository at this branch, tag or
/// commit.
fn same_git(url: &str, at: Option<(&str, &str)>, source: &str, versioned: bool) -> bool {
    let Some(locked) = source.strip_prefix("git+") else {
        return false;
    };
    // After `#` comes the commit that it was then.
    let locked = locked.split('#').next().unwrap_or(locked);
    let (locked_url, query) = match locked.split_once('?') {
        Some((url, query)) => (url, Some(query)),
        None => (locked, None),
    };
    let implied = |at: Option<(&str, &str)>| !versioned && at == Some(("branch", "master"));
    let locked_at = query.map(|q| q.split_once('=').unwrap_or((q, "")));
    let same_at = match (
        at.filter(|_| !implied(at)),
        locked_at.filter(|_| !implied(locked_at)),
    ) {
        (None, None) => true,
        (Some((kind, name)), Some((locked_kind, locked))) => {
            // Version 4 escapes the name as in a form, older ones do not.
            kind == locked_kind && (name == locked || form_encoded(name) == locked)
        }
        _ => false,
    };
    same_at && canonical_url(url) == canonical_url(locked_url)
}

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
