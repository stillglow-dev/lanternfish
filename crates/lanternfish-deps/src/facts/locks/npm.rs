//! Reader for `package-lock.json` and `npm-shrinkwrap.json`: bytes to a
//! [`LockGraph`].
//!
//! Versions 2 and 3 list packages by the path they are installed at
//! (`packages`), version 1 nests them (`dependencies` in `dependencies`).
//! Both state edges by name only. The target is what Node finds: the
//! package of that name in the parent's own folder, or else in the nearest
//! folder above.
//!
//! Version 1 has no entry for the project itself, so it does not state what
//! the project depends on directly.

mod json;
mod places;

#[cfg(test)]
mod tests;

use std::collections::HashSet;

use self::json::{Member, Object, Stop, Value};
use self::places::{Folder, Landing, Places, ROOT, Slot};
use super::{
    EdgeKind, EntrySource, LockCaps, LockDraft, LockEdge, LockEntry, LockFormat, LockGraph,
    LockReason, flag,
};
use crate::model::{Ecosystem, name_error, normalize_name};
use crate::parser::Limits;

/// Bytes over [`LockCaps::key_bytes`] up to which a skipped key still gets
/// its folder, so that a walk from a parent below the cap ends there and
/// does not go on to another package: `/node_modules/` and a name. A longer
/// name has no entry anywhere.
const BELOW_KEY: usize = "/node_modules/".len() + 512;

/// Read one lockfile. A version without a fixture in the tests is not read.
pub fn read(bytes: &[u8], limits: &Limits, caps: &LockCaps) -> LockGraph {
    read_counted(bytes, limits, caps).0
}

/// The graph, and the lookups that its path walks took.
fn read_counted(bytes: &[u8], limits: &Limits, caps: &LockCaps) -> (LockGraph, usize) {
    let mut draft = LockDraft::new(LockFormat::Npm, None);
    let Ok(text) = std::str::from_utf8(bytes) else {
        return (draft.stopped(LockReason::NotUtf8, caps), 0);
    };
    let doc = match json::parse(text, limits.max_nesting) {
        Ok(doc) => doc,
        Err(Stop::Depth) => return (draft.stopped(LockReason::DepthCap, caps), 0),
        Err(Stop::Syntax) => return (draft.stopped(LockReason::ParseError, caps), 0),
    };
    let Value::Object(top) = &doc.value else {
        return (draft.stopped(LockReason::ParseError, caps), 0);
    };
    let version = match top.get("lockfileVersion") {
        Some(Value::Number(n)) => *n,
        _ => return (draft.stopped(LockReason::UnsupportedVersion, caps), 0),
    };
    draft.format_version = Some(version.to_string());
    if doc.repeated > 0 {
        draft.skipped = doc.repeated;
        draft.losses.lose_entries(LockReason::LinesSkipped);
    }
    let mut reader = Reader {
        caps,
        draft,
        places: Places::new(),
        resolved: Vec::new(),
        stated: Vec::new(),
    };
    let done = match (version, top.get("packages"), top.get("dependencies")) {
        ("2" | "3", Some(Value::Object(packages)), _) => reader.packages(packages),
        ("1", None, Some(Value::Object(dependencies))) => {
            // npm calls a file without it "ancient": it does not say what
            // the packages need.
            if !matches!(top.get("requires"), Some(Value::Bool(true))) {
                reader.draft.losses.lose_edges(LockReason::EdgesNotStated);
            }
            reader.nested(dependencies, ROOT)
        }
        // npm leaves the list out for a project that depends on nothing.
        ("1", None, None) => Ok(()),
        ("1" | "2" | "3", ..) => Err(LockReason::ParseError),
        _ => Err(LockReason::UnsupportedVersion),
    };
    if let Err(why) = done {
        return (reader.draft.stopped(why, caps), 0);
    }
    reader.edges();
    (reader.draft.read_to_end(caps), reader.places.lookups)
}

/// A dependency as an entry states it.
struct Stated<'t> {
    parent: u32,
    /// Where the walk starts.
    from: Folder,
    name: &'t str,
    /// The range or address. It can hold credentials, so it is only
    /// compared here.
    spec: &'t str,
    kind: EdgeKind,
}

/// An entry of `packages` or a pointer to one.
enum Package<'t> {
    Entry {
        entry: LockEntry,
        resolved: Option<&'t str>,
    },
    Link {
        to: &'t str,
    },
}

struct Reader<'t, 'c> {
    caps: &'c LockCaps,
    draft: LockDraft,
    places: Places<'t>,
    /// `resolved` of each entry, without its `#...`.
    resolved: Vec<Option<&'t str>>,
    stated: Vec<Stated<'t>>,
}

/// A field that is text. The outer `None`: it is something else.
fn text<'t>(o: &'t Object<'_>, key: &str) -> Option<Option<&'t str>> {
    match o.get(key) {
        None => Some(None),
        Some(Value::Text(t)) => Some(Some(t.as_ref())),
        Some(_) => None,
    }
}

/// A field that is true or false, or left out for false. `None`: it is
/// something else.
fn truth(o: &Object<'_>, key: &str) -> Option<bool> {
    match o.get(key) {
        None => Some(false),
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => None,
    }
}

/// The flags an entry states. `None`: one of them is not true or false.
fn flags(o: &Object<'_>) -> Option<u32> {
    [
        ("dev", flag::DEV),
        ("optional", flag::OPTIONAL),
        ("peer", flag::PEER),
        ("devOptional", flag::DEV_OPTIONAL),
    ]
    .into_iter()
    .try_fold(0, |all, (key, bit)| {
        Some(if truth(o, key)? { all | bit } else { all })
    })
}

/// The kind of source that an address states. Whatever is not known to be
/// something else counts as a registry, so that a question about a registry
/// package finds it.
fn source_of(address: &str) -> EntrySource {
    let starts = |all: &[&str]| all.iter().any(|p| address.starts_with(p));
    if starts(&["file:"]) {
        EntrySource::Local
    } else if starts(&[
        "git+",
        "git:",
        "git@",
        "github:",
        "gitlab:",
        "bitbucket:",
        "gist:",
        "https://codeload.github.com/",
    ]) {
        EntrySource::Git
    } else {
        EntrySource::Registry
    }
}

/// Name and version of `npm:<name>@<version>`, the target of an alias.
fn alias(spec: &str) -> Option<(&str, &str)> {
    let target = spec.strip_prefix("npm:")?;
    match target.rfind('@') {
        None | Some(0) => Some((target, "")),
        Some(at) => Some((&target[..at], &target[at + 1..])),
    }
}

/// An address without its `#...`.
fn without_fragment(address: &str) -> &str {
    address.split('#').next().unwrap_or(address)
}

impl<'t> Reader<'t, '_> {
    /// An entry was skipped.
    fn skip_entry(&mut self) {
        self.draft.skipped = self.draft.skipped.saturating_add(1);
        self.draft.losses.lose_entries(LockReason::LinesSkipped);
    }

    /// Something that states edges was skipped.
    fn skip_edges(&mut self) {
        self.draft.skipped = self.draft.skipped.saturating_add(1);
        self.draft.losses.lose_edges(LockReason::LinesSkipped);
    }

    /// Whether a text can be a version. An address or a path is none: it can
    /// hold credentials.
    fn is_version(&self, v: &str) -> bool {
        !v.is_empty()
            && v.len() <= self.caps.version_bytes
            && v.bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'+'))
    }

    /// Add an entry and put it in its folder.
    fn push(
        &mut self,
        folder: Folder,
        entry: LockEntry,
        resolved: Option<&'t str>,
    ) -> Result<u32, LockReason> {
        if self.draft.entries.len() >= self.caps.entries {
            return Err(LockReason::EntryCap);
        }
        let n = self.draft.entries.len() as u32;
        self.draft.entries.push(entry);
        self.resolved.push(resolved.map(without_fragment));
        self.places.set(folder, Slot::Entry(n));
        Ok(n)
    }

    // -------------------------------------------------- versions 2 and 3

    fn packages(&mut self, packages: &'t Object<'t>) -> Result<(), LockReason> {
        let members = &packages.members;
        if !members.is_empty() && members.iter().all(|m| !m.key.is_empty()) {
            // The project itself is missing, and with it what it needs.
            self.draft.losses.lose_entries(LockReason::LinesSkipped);
        }
        let mut links: Vec<(Folder, &str)> = Vec::new();
        for m in members {
            let place = if m.key.len() <= self.caps.key_bytes + BELOW_KEY {
                self.places.add(&m.key)
            } else {
                None
            };
            let Some((folder, name)) = place else {
                self.skip_entry();
                continue;
            };
            let package = if m.key.len() <= self.caps.key_bytes {
                self.package(name, m)
            } else {
                None
            };
            match package {
                None => {
                    self.places.set(folder, Slot::Skipped);
                    self.skip_entry();
                }
                Some(Package::Link { to }) => {
                    self.places.set(folder, Slot::BrokenLink);
                    links.push((folder, to));
                }
                Some(Package::Entry { entry, resolved }) => {
                    let n = self.push(folder, entry, resolved)?;
                    if let Value::Object(fields) = &m.value {
                        self.sections(n, folder, fields, name.is_none());
                    }
                }
            }
        }
        // Found first and set afterwards, so that a link to a link stays
        // broken whatever the order of the two.
        let found: Vec<(Folder, Slot)> = links
            .into_iter()
            .map(|(folder, to)| {
                let slot = self.places.find(to).map(|f| self.places.slot(f));
                match slot {
                    Some(s @ (Slot::Entry(_) | Slot::Skipped)) => (folder, s),
                    _ => (folder, Slot::BrokenLink),
                }
            })
            .collect();
        for (folder, slot) in found {
            if slot == Slot::BrokenLink {
                // Said here and not only by an edge: nothing states an edge
                // to a workspace member that no other one uses.
                self.draft.losses.lose_entries(LockReason::Dangling);
            }
            self.places.set(folder, slot);
        }
        Ok(())
    }

    /// One member of `packages`. `installed` is the name in its path, if it
    /// is in a `node_modules`. `None`: it is broken.
    fn package(&self, installed: Option<&str>, m: &'t Member<'t>) -> Option<Package<'t>> {
        let Value::Object(o) = &m.value else {
            return None;
        };
        if truth(o, "link")? {
            return text(o, "resolved")?.map(|to| Package::Link { to });
        }
        // Old versions of npm write `false` for "not known".
        let resolved = match o.get("resolved") {
            Some(Value::Bool(false)) => None,
            _ => text(o, "resolved")?,
        };
        let source = match installed {
            None => EntrySource::Local,
            Some(_) => resolved.map_or(EntrySource::Registry, source_of),
        };
        // Its own name if it states one, as an alias does. A plain folder
        // that states none has none. npm would take the name of the folder,
        // but that is not a coordinate, and for the root not in the bytes.
        let name = match text(o, "name")?.or(installed) {
            None => String::new(),
            Some(raw) => {
                let name = normalize_name(Ecosystem::Npm, raw);
                if name_error(Ecosystem::Npm, &name).is_some() {
                    return None;
                }
                name
            }
        };
        let version = match text(o, "version")? {
            Some(v) if self.is_version(v) => v.to_string(),
            None if source != EntrySource::Registry => String::new(),
            _ => return None,
        };
        Some(Package::Entry {
            entry: LockEntry {
                name,
                version,
                source,
                flags: Some(flags(o)?),
                line: Some(m.line),
            },
            resolved,
        })
    }

    /// The dependencies that an entry of `packages` states. Those for
    /// development are installed only for a `local` package.
    fn sections(&mut self, parent: u32, from: Folder, o: &'t Object<'t>, local: bool) {
        let mut optional: HashSet<&str> = HashSet::new();
        if let Some(Value::Object(names)) = o.get("optionalDependencies") {
            optional.extend(names.members.iter().map(|m| m.key.as_ref()));
        }
        let mut optional_peers: HashSet<&str> = HashSet::new();
        match o.get("peerDependenciesMeta") {
            None => {}
            Some(Value::Object(metas)) => {
                for m in &metas.members {
                    let marked = match &m.value {
                        Value::Object(meta) => truth(meta, "optional"),
                        _ => None,
                    };
                    match marked {
                        Some(true) => {
                            optional_peers.insert(m.key.as_ref());
                        }
                        Some(false) => {}
                        None => self.skip_edges(),
                    }
                }
            }
            Some(_) => self.skip_edges(),
        }
        for (section, kind) in [
            ("dependencies", EdgeKind::Normal),
            ("optionalDependencies", EdgeKind::Optional),
            ("peerDependencies", EdgeKind::Peer),
            ("devDependencies", EdgeKind::Dev),
        ] {
            if kind == EdgeKind::Dev && !local {
                continue;
            }
            self.section(parent, from, o.get(section), |name| match kind {
                // npm lists an optional one in both sections.
                EdgeKind::Normal if optional.contains(name) => None,
                EdgeKind::Peer if optional_peers.contains(name) => Some(EdgeKind::OptionalPeer),
                _ => Some(kind),
            });
        }
    }

    /// Note the dependencies of one section, `{name: range}`.
    fn section(
        &mut self,
        parent: u32,
        from: Folder,
        section: Option<&'t Value<'t>>,
        kind_of: impl Fn(&str) -> Option<EdgeKind>,
    ) {
        let members = match section {
            None => return,
            Some(Value::Object(o)) => &o.members,
            Some(_) => return self.skip_edges(),
        };
        for m in members {
            let Value::Text(spec) = &m.value else {
                self.skip_edges();
                continue;
            };
            if let Some(kind) = kind_of(&m.key) {
                self.stated.push(Stated {
                    parent,
                    from,
                    name: &m.key,
                    spec,
                    kind,
                });
            }
        }
    }

    // --------------------------------------------------------- version 1

    /// `dependencies` of the file or of an entry. As deep as the file is
    /// nested, which [`json::parse`] has bounded.
    fn nested(&mut self, dependencies: &'t Object<'t>, within: Folder) -> Result<(), LockReason> {
        for m in &dependencies.members {
            let folder = self.places.add_package(within, &m.key);
            let Value::Object(o) = &m.value else {
                self.places.set(folder, Slot::Skipped);
                self.skip_entry();
                continue;
            };
            let entry = if m.key.len() <= self.caps.key_bytes {
                self.nested_entry(o, m)
            } else {
                None
            };
            match entry {
                None => {
                    self.places.set(folder, Slot::Skipped);
                    self.skip_entry();
                }
                Some(entry) => {
                    let n = self.push(folder, entry, None)?;
                    self.section(n, folder, o.get("requires"), |_| Some(EdgeKind::NotStated));
                }
            }
            // Also below an entry that was skipped.
            match o.get("dependencies") {
                None => {}
                Some(Value::Object(inner)) => self.nested(inner, folder)?,
                Some(_) => self.skip_entry(),
            }
        }
        Ok(())
    }

    /// One entry of version 1. `None`: it is broken.
    fn nested_entry(&self, o: &Object<'_>, m: &Member<'_>) -> Option<LockEntry> {
        let stated = text(o, "version")??;
        // `version` is a version, an alias or an address.
        let (name, version, source) = if let Some((name, version)) = alias(stated) {
            (name, version, EntrySource::Registry)
        } else if self.is_version(stated) {
            (m.key.as_ref(), stated, EntrySource::Registry)
        } else {
            let source = match source_of(stated) {
                EntrySource::Registry
                    if stated.starts_with("https://") || stated.starts_with("http://") =>
                {
                    EntrySource::Other
                }
                EntrySource::Registry => return None,
                known => known,
            };
            (m.key.as_ref(), "", source)
        };
        if source == EntrySource::Registry && !self.is_version(version) {
            return None;
        }
        let name = normalize_name(Ecosystem::Npm, name);
        if name_error(Ecosystem::Npm, &name).is_some() {
            return None;
        }
        Some(LockEntry {
            name,
            version: version.to_string(),
            source,
            flags: Some(flags(o)?),
            line: Some(m.line),
        })
    }

    // ------------------------------------------------------------- edges

    /// Find the target of every stated dependency.
    fn edges(&mut self) {
        self.places.finish();
        let names: HashSet<String> = self.draft.entries.iter().map(|e| e.name.clone()).collect();
        let mut over_cap = false;
        for s in std::mem::take(&mut self.stated) {
            let landing = if over_cap {
                // No edges any more, but a package that the file lacks is
                // missing from the entries too, and shows without a walk.
                Landing::Nowhere
            } else {
                self.places.walk(s.from, s.name, self.caps)
            };
            match landing {
                Landing::At(Slot::Entry(child)) => {
                    self.address(child, s.spec);
                    self.draft.edges.push(LockEdge {
                        child,
                        parent: s.parent,
                        kind: s.kind,
                        one_of: false,
                    });
                    over_cap = self.draft.edges.len() > self.caps.edges;
                }
                // Already said when it was skipped.
                Landing::At(Slot::Skipped | Slot::Empty) => {}
                Landing::At(Slot::BrokenLink) | Landing::TooDeep => self.dangling(),
                Landing::OutOfLookups => over_cap = true,
                Landing::Nowhere => {}
            }
            let may_be_absent = matches!(
                s.kind,
                EdgeKind::Optional | EdgeKind::Peer | EdgeKind::OptionalPeer
            );
            if over_cap {
                self.draft.losses.lose_edges(LockReason::EdgeCap);
            }
            if may_be_absent || !matches!(landing, Landing::Nowhere | Landing::OutOfLookups) {
                continue;
            }
            if !over_cap {
                self.dangling();
            }
            let target = alias(s.spec).map_or(s.name, |(name, _)| name);
            if !names.contains(&normalize_name(Ecosystem::Npm, target)) {
                self.draft.losses.lose_entries(LockReason::Dangling);
            }
        }
    }

    fn dangling(&mut self) {
        self.draft.dangling = self.draft.dangling.saturating_add(1);
        self.draft.losses.lose_edges(LockReason::Dangling);
    }

    /// An entry that was fetched from exactly the address that a dependency
    /// asks for is no registry package. The entry alone does not tell: a
    /// registry has addresses too.
    fn address(&mut self, child: u32, spec: &str) {
        let is_url = spec.starts_with("https://") || spec.starts_with("http://");
        let n = child as usize;
        if is_url
            && self.draft.entries[n].source == EntrySource::Registry
            && self.resolved[n] == Some(without_fragment(spec))
        {
            self.draft.entries[n].source = EntrySource::Other;
        }
    }
}
