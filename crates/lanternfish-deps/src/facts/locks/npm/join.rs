//! Which entries of a `package-lock.json` the modules of a snapshot start
//! from, and whether each `package.json` still agrees with it.

use super::super::join::{NOT_COMPARED, STALE, before_comparing, satisfies};
use super::super::{LockModule, LockOccurrence, LockStart, StartKind, StartsState};
use super::*;
use crate::js::{Spec, classify_spec, is_semver_range};
use crate::model::ModuleIdx;
use crate::parser::SourceFile;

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
}

/// A module that a lockfile is in force for.
#[derive(Debug)]
pub(crate) struct Manifest<'m> {
    pub(crate) module: ModuleIdx,
    /// Its folder, relative to that of the lockfile; `""` for the same.
    pub(crate) dir: &'m str,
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
    let (graph, modules) = read_beside(&file.bytes, limits, caps, |graph, mut beside| {
        manifests
            .iter()
            .map(|m| start(m, graph, beside.as_deref_mut(), caps))
            .collect()
    });
    let mut o = LockOccurrence::read(file.path.clone(), file.blob_oid.clone(), graph);
    o.modules = modules;
    o
}

fn start(
    m: &Manifest<'_>,
    graph: &LockGraph,
    beside: Option<&mut Beside<'_>>,
    caps: &LockCaps,
) -> LockModule {
    let mut out = LockModule {
        module: m.module,
        state: before_comparing(m.in_full, !m.declared.is_empty(), beside.is_some()),
        starts: Vec::new(),
    };
    if let Some(beside) = beside {
        if beside.written.is_some() {
            nested(m, graph, beside, caps, &mut out);
        } else {
            listed(m, graph, beside, caps, &mut out);
        }
    }
    out
}

/// The names that each kind of declaration has.
fn names<'m>(m: &Manifest<'m>, of: impl Fn(EdgeKind) -> bool) -> HashSet<&'m str> {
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
    fn of(m: &Manifest<'m>) -> Self {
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
fn listed(
    m: &Manifest<'_>,
    graph: &LockGraph,
    beside: &mut Beside<'_>,
    caps: &LockCaps,
    out: &mut LockModule,
) {
    let folder = beside.places.find(m.dir);
    let own = folder.and_then(|f| match beside.places.slot(f) {
        Slot::Entry(n) => Some((f, n, *beside.own.get(&f)?)),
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
            Landing::At(Slot::Entry(n)) => graph.entries.get(n as usize),
            Landing::At(_) | Landing::Nowhere => None,
            Landing::TooDeep | Landing::OutOfLookups => {
                out.state = out.state.first(NOT_COMPARED);
                continue;
            }
        };
        let state = match found {
            // The same text: whatever npm took for it then, it takes now.
            Some(_) if *locked == d.spec => StartsState::Read,
            Some(e) => moved(d, locked, e),
            // npm does not have to install a peer.
            None if d.kind == EdgeKind::Peer && *locked == d.spec => StartsState::Read,
            None => STALE,
        };
        out.state = out.state.first(state);
    }
}

/// A declaration whose text is not the one the lockfile repeats. It agrees
/// only if what is installed is what the new text asks for as well.
fn moved(d: &Declared<'_>, locked: &str, e: &LockEntry) -> StartsState {
    let (name, range) = match classify_spec(d.spec.trim()) {
        Spec::Range(range) => (d.name, range),
        Spec::Alias(name, range) => (name, range),
        // An address, and not the one that was locked.
        _ => return STALE,
    };
    match e.source {
        // A member of the workspace, unless it was asked for by its path:
        // its version moves with the ranges.
        EntrySource::Local if !matches!(classify_spec(locked.trim()), Spec::Path(..)) => {
            StartsState::Read
        }
        EntrySource::Registry if same_name(name, e) => match in_range(range, e) {
            // A tag: it says nothing of a version, and it is new.
            Fit::Tag | Fit::Outside => STALE,
            Fit::Inside => StartsState::Read,
            Fit::Unknown => NOT_COMPARED,
        },
        _ => STALE,
    }
}

// -------------------------------------------------------------- version 1

/// The file does not list what the project needs. Each declaration has to
/// be found among the packages at the top, and be what is installed there.
fn nested(
    m: &Manifest<'_>,
    graph: &LockGraph,
    beside: &mut Beside<'_>,
    caps: &LockCaps,
    out: &mut LockModule,
) {
    let decided = Decided::of(m);
    for d in &m.declared {
        // npm of that time installs no peers.
        if d.kind == EdgeKind::Peer || decided.elsewhere(d) {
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
                out.state = out.state.first(STALE);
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
            (Some(e), Some((version, from))) => installed(d, e, version, *from),
            _ => NOT_COMPARED,
        };
        out.state = out.state.first(state);
    }
}

/// Whether a version 1 entry, with its `version` and `from`, is what a
/// declaration asks for.
fn installed(d: &Declared<'_>, e: &LockEntry, version: &str, from: Option<&str>) -> StartsState {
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
    match in_range(range, e) {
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

/// A relative path without the parts that say nothing.
fn plain_path(path: &str) -> Vec<&str> {
    path.trim()
        .split('/')
        .filter(|p| !matches!(*p, "" | "."))
        .collect()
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

fn in_range(range: &str, e: &LockEntry) -> Fit {
    if matches!(range.trim(), "" | "*" | "x" | "X") {
        // Also a pre-release, if there is nothing else.
        return Fit::Inside;
    }
    match satisfies(Ecosystem::Npm, range, &e.version) {
        _ if !is_semver_range(range) => Fit::Tag,
        Some(true) => Fit::Inside,
        Some(false) => Fit::Outside,
        None => Fit::Unknown,
    }
}
