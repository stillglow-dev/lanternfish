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
//! the project depends on directly. [`join`] finds that out. It does not state
//! peers either, and nothing finds that out.

mod address;
pub(crate) mod config;
pub mod join;
mod json;
mod places;
pub(super) mod semver;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};

use self::address::{Address, Tells, without_fragment};
use self::json::{Document, Member, Object, Stop, Value};
use self::places::{Folder, Landing, Places, ROOT, Slot};
use super::{
    EdgeKind, EntrySource, LockCaps, LockDraft, LockEdge, LockEntry, LockFormat, LockGraph,
    LockReason, LockState, flag,
};
use crate::model::{Ecosystem, name_error, normalize_name};
use crate::parser::Limits;

/// Bytes over [`LockCaps::key_bytes`] up to which a skipped key still gets
/// its folder, so that a walk from a parent below the cap ends there and
/// does not go on to another package: `/node_modules/` and a name. A longer
/// name has no entry anywhere.
const BELOW_KEY: usize = "/node_modules/".len() + 512;

/// The marks that npm 12 leaves where it has changed a package: on the project
/// a checksum of the rules, and on a package what was done to it.
const CHANGED: [&str; 5] = [
    "packageExtensionsHash",
    "npmExtensionHash",
    "packageExtensionsApplied",
    "npmExtensionApplied",
    "patched",
];

/// Read one lockfile. A version without a fixture in the tests is not read.
pub fn read(bytes: &[u8], limits: &Limits, caps: &LockCaps) -> LockGraph {
    read_counted(bytes, limits, caps).0
}

/// The graph, and the lookups that its path walks took.
fn read_counted(bytes: &[u8], limits: &Limits, caps: &LockCaps) -> (LockGraph, usize) {
    read_beside(bytes, limits, caps, |_, beside| {
        beside.map_or(0, |b| b.places.lookups)
    })
}

/// What the file states and a graph does not hold, because it names folders
/// or addresses. It lives as long as the text and is never stored.
struct Beside<'t> {
    /// Which folder has which entry.
    places: Places<'t>,
    /// The fields of every entry that is not in a `node_modules`: the
    /// packages of this repository (versions 2 and 3).
    own: HashMap<Folder, Own<'t>>,
    /// Every dependency that has a target, with the text that asks for it.
    asked: Vec<Asked<'t>>,
    /// The entries that state a peer which has to be there, and no folder has
    /// it. A lockfile has none if npm was told to leave peers out. Version 1
    /// does not state peers.
    without_peer: HashSet<u32>,
    /// The entries that need a package which has no entry, or of which it is
    /// not known what they need.
    gaps: HashSet<u32>,
    /// The entries that state an optional dependency which has no entry. npm
    /// lists one also where it cannot be installed, but it can lose them.
    without_optional: HashSet<u32>,
    /// The entries that npm marked as `extraneous`: nothing needs them, and
    /// only some versions of npm take them away.
    extraneous: HashSet<u32>,
    /// The entries that state an optional peer which has no entry, and which
    /// something else asks for that has none either. Once npm finds that, it
    /// can give it to these as well.
    peer_can_come: HashSet<u32>,
    /// Whether npm finds something missing that it looks for when it installs,
    /// or a link that leads nowhere. It refuses the lockfile then.
    is_refused: bool,
    /// Whether a package of a registry has a checksum and no address. npm asks
    /// the registry for the version then, and refuses the whole file if the
    /// checksum is that of another one.
    has_lone_checksum: bool,
    /// Whether two packages have one checksum, so that one of the two is wrong.
    has_wrong_checksum: bool,
    /// Whether an entry has a mark of a package that npm 12 has changed. It
    /// refuses one in a file of version 2 or 3, and older versions pass over
    /// it.
    is_changed: bool,
    /// Whether an entry other than the project has a script for its
    /// installation.
    has_scripts: bool,
    /// Whether something was skipped of which it is not known who needs it.
    lost: bool,
    /// For version 1, what each entry has. `None` for the later versions.
    written: Option<Vec<Written<'t>>>,
    /// The folder of each entry.
    folders: Vec<Folder>,
    /// Where each entry was fetched from.
    addresses: Vec<Address<'t>>,
    /// The entries of which the address does not confirm the version, or has
    /// another one: npm installs what is at the address.
    unconfirmed: HashSet<u32>,
}

/// Fields of a version 1 entry as written.
struct Written<'t> {
    version: &'t str,
    from: Option<&'t str>,
}

/// The entry of a package of this repository.
#[derive(Clone, Copy)]
struct Own<'t> {
    /// Its folder as the file writes it; `""` for the project itself.
    key: &'t str,
    fields: &'t Object<'t>,
}

/// An edge as the parent states it.
struct Asked<'t> {
    parent: u32,
    child: u32,
    /// The name asked for, which can be an alias.
    name: &'t str,
    spec: &'t str,
    kind: EdgeKind,
    /// Whether npm leaves the child as it is when it locks again: the parent
    /// brought it along, or a package above the child has a lockfile that
    /// decides.
    as_it_is: bool,
    /// Whether npm holds no override to the child: it came with a package,
    /// also one of this repository, or has a lockfile of its own.
    came_along: bool,
    /// Whether the parent or the child came with a package.
    is_in_bundle: bool,
}

/// Read one lockfile and hand the graph to `then`, with what lies beside it
/// unless the entries are not read.
fn read_beside<R>(
    bytes: &[u8],
    limits: &Limits,
    caps: &LockCaps,
    then: impl FnOnce(&LockGraph, Option<&mut Beside<'_>>) -> R,
) -> (LockGraph, R) {
    let mut draft = LockDraft::new(LockFormat::Npm, None);
    // An editor can put a byte order mark at the start. It is not content.
    let text = std::str::from_utf8(bytes).map(|t| t.strip_prefix('\u{feff}').unwrap_or(t));
    let doc = match text.map(|t| json::parse(t, limits.max_nesting)) {
        Ok(Ok(doc)) => Ok(doc),
        Ok(Err(Stop::Depth)) => Err(LockReason::DepthCap),
        Ok(Err(Stop::Syntax)) => Err(LockReason::ParseError),
        Err(_) => Err(LockReason::NotUtf8),
    };
    let read = match &doc {
        Ok(doc) => read_document(&mut draft, doc, caps),
        Err(why) => Err(*why),
    };
    match read {
        Ok(mut beside) => {
            let g = draft.read_to_end(caps);
            let known = g.status().entries_state() != LockState::NotRead;
            let r = then(&g, known.then_some(&mut beside));
            (g, r)
        }
        Err(why) => {
            let g = draft.stopped(why, caps);
            let r = then(&g, None);
            (g, r)
        }
    }
}

fn read_document<'t>(
    draft: &mut LockDraft,
    doc: &'t Document<'t>,
    caps: &LockCaps,
) -> Result<Beside<'t>, LockReason> {
    let Value::Object(top) = &doc.value else {
        return Err(LockReason::ParseError);
    };
    let version = match top.get("lockfileVersion") {
        Some(Value::Number(n)) => *n,
        _ => return Err(LockReason::UnsupportedVersion),
    };
    draft.format_version = Some(version.to_string());
    let lost = doc.repeated > 0;
    if lost {
        draft.skipped = doc.repeated;
        draft.losses.lose_entries(LockReason::LinesSkipped);
    }
    let mut reader = Reader {
        caps,
        draft,
        beside: Beside {
            places: Places::new(),
            own: HashMap::new(),
            asked: Vec::new(),
            without_peer: HashSet::new(),
            gaps: HashSet::new(),
            without_optional: HashSet::new(),
            extraneous: HashSet::new(),
            peer_can_come: HashSet::new(),
            is_refused: false,
            has_lone_checksum: false,
            has_wrong_checksum: false,
            is_changed: false,
            has_scripts: false,
            lost,
            written: (version == "1").then(Vec::new),
            folders: Vec::new(),
            addresses: Vec::new(),
            unconfirmed: HashSet::new(),
        },
        in_bundle: HashSet::new(),
        bundlers: HashMap::new(),
        bundles: HashMap::new(),
        locks_below: HashSet::new(),
        stated: Vec::new(),
    };
    match (version, top.get("packages"), top.get("dependencies")) {
        ("2" | "3", Some(Value::Object(packages)), _) => reader.packages(packages)?,
        ("1", None, Some(Value::Object(dependencies))) => {
            // npm calls a file without it "ancient": it does not say what
            // the packages need.
            if !matches!(top.get("requires"), Some(Value::Bool(true))) {
                reader.draft.losses.lose_edges(LockReason::EdgesNotStated);
            }
            reader.nested(dependencies, ROOT)?;
        }
        // npm leaves the list out for a project that depends on nothing.
        ("1", None, None) => {}
        ("1" | "2" | "3", ..) => return Err(LockReason::ParseError),
        _ => return Err(LockReason::UnsupportedVersion),
    }
    reader.edges();
    Ok(reader.beside)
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
        address: Address<'t>,
    },
    Link {
        to: &'t str,
    },
}

struct Reader<'t, 'c> {
    caps: &'c LockCaps,
    draft: &'c mut LockDraft,
    beside: Beside<'t>,
    /// The entries that came with another package.
    in_bundle: HashSet<u32>,
    /// The package that brought along what is in a folder: the outermost one.
    bundlers: HashMap<Folder, Folder>,
    /// The names that a package brings along. Not those of a package of this
    /// repository: npm installs them like any other.
    bundles: HashMap<u32, HashSet<&'t str>>,
    /// The entries that bring a lockfile of their own.
    locks_below: HashSet<u32>,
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

/// Whether a folder, relative to that of the lockfile, is outside of it.
fn is_outside(dir: &str) -> bool {
    dir == ".." || dir.starts_with("../")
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
pub(crate) fn alias(spec: &str) -> Option<(&str, &str)> {
    let target = spec.strip_prefix("npm:")?;
    match target.rfind('@') {
        None | Some(0) => Some((target, "")),
        Some(at) => Some((&target[..at], &target[at + 1..])),
    }
}

impl<'t> Reader<'t, '_> {
    /// An entry was skipped.
    fn skip_entry(&mut self) {
        self.draft.skipped = self.draft.skipped.saturating_add(1);
        self.draft.losses.lose_entries(LockReason::LinesSkipped);
    }

    /// Something that states edges of `parent` was skipped.
    fn skip_edges(&mut self, parent: u32) {
        self.beside.gaps.insert(parent);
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
        address: Address<'t>,
    ) -> Result<u32, LockReason> {
        if self.draft.entries.len() >= self.caps.entries {
            return Err(LockReason::EntryCap);
        }
        let n = self.draft.entries.len() as u32;
        self.draft.entries.push(entry);
        if address.tells == Tells::Another {
            self.draft.losses.lose_entries(LockReason::AddressMismatch);
        }
        self.beside.addresses.push(address);
        self.beside.folders.push(folder);
        self.beside.places.set(folder, Slot::Entry(n));
        Ok(n)
    }

    /// What an entry says of packages that came with another one. Version 1
    /// says `bundled` for `inBundle`, and nothing else. A field that is not
    /// what npm writes says nothing, so that more is compared and not less.
    /// The same for the mark of one that nothing needs.
    fn note_marks(&mut self, n: u32, folder: Folder, fields: &'t Object<'t>) {
        let is_set = |k| truth(fields, k) == Some(true);
        if is_set("extraneous") {
            self.beside.extraneous.insert(n);
        }
        self.beside.has_scripts |=
            folder != ROOT && truth(fields, "hasInstallScript") != Some(false);
        if is_set("inBundle") || is_set("bundled") {
            self.in_bundle.insert(n);
        }
        // A lockfile of a package of this repository decides on nothing here.
        let is_own = self.beside.own.contains_key(&folder);
        if is_set("hasShrinkwrap") && !is_own {
            self.locks_below.insert(n);
            self.beside.places.set_locks_below(folder);
        }
        if let (false, Some(Value::Texts(names))) = (is_own, fields.get("bundleDependencies")) {
            let names = names.iter().map(AsRef::as_ref);
            self.bundles.insert(n, names.collect());
        }
    }

    /// Note which package brought each entry along. What a package of this
    /// repository names has the same mark, but npm installs it, so it counts
    /// for none. A mark below such an entry does not tell whose it is.
    fn find_bundlers(&mut self) {
        if self.in_bundle.is_empty() {
            return;
        }
        let places = &self.beside.places;
        let is_marked = |folder| match places.slot(folder) {
            Slot::Entry(n) => self.in_bundle.contains(&n),
            _ => false,
        };
        let mut found: HashMap<Folder, Folder> = HashMap::new();
        for (folder, above) in places.installed() {
            if above == ROOT || self.beside.own.contains_key(&above) {
                continue;
            }
            let bundler = match found.get(&above) {
                Some(bundler) => *bundler,
                None if is_marked(folder) && !is_marked(above) => above,
                None => continue,
            };
            found.insert(folder, bundler);
        }
        self.bundlers = found;
    }

    /// Whether the parent brings along what it asks for here. That goes by the
    /// name: next to that, a package has dependencies like any other. Versions
    /// 2 and 3 repeat the names that the package lists, and npm goes by those
    /// alone. Version 1 has only the marks: see [`Asked::came_along`].
    fn brings(&self, s: &Stated<'_>) -> bool {
        let names = self.bundles.get(&s.parent);
        names.is_some_and(|names| names.contains(s.name))
    }

    /// Whether npm leaves `child` as it is when it locks again, whatever its
    /// version is. `npm ls` holds it to what is asked for all the same. What
    /// came along and asks for something is not left out: npm adds what does
    /// not fit.
    fn is_taken_as_it_is(&self, s: &Stated<'_>, child: u32) -> bool {
        let folder = self.beside.folders[child as usize];
        self.beside.places.is_locked_above(folder) || self.brings(s)
    }

    /// Whether `child` came along and states a name that is neither that of its
    /// folder nor one that is asked for by an alias. What came along is in the
    /// archive of another package, and npm does not go by the name.
    fn has_another_name(&self, s: &Stated<'_>, child: u32) -> bool {
        if !(self.in_bundle.contains(&child) || self.brings(s)) {
            return false;
        }
        let stated = &self.draft.entries[child as usize].name;
        let is_it = |name: &str| normalize_name(Ecosystem::Npm, name) == *stated;
        !is_it(s.name) && !alias(s.spec).is_some_and(|(name, _)| is_it(name))
    }

    /// Whether the parent brings a copy along, and `child` is not that one but
    /// one further up. If the parent came along itself, its copy can lie where
    /// the package had it that brought both.
    fn lacks_its_own(&self, s: &Stated<'_>, child: u32) -> bool {
        let folder = self.beside.folders[child as usize];
        let bundler = self.bundlers.get(&s.from);
        self.brings(s)
            && !self.beside.places.is_directly_in(folder, s.from)
            && (bundler.is_none() || bundler != self.bundlers.get(&folder))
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
                self.beside.places.add(&m.key)
            } else {
                None
            };
            let Some((folder, name)) = place else {
                self.beside.lost = true;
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
                    self.beside.places.set(folder, Slot::Skipped);
                    self.skip_entry();
                }
                Some(Package::Link { to }) => {
                    self.beside.places.set(folder, Slot::BrokenLink);
                    links.push((folder, to));
                }
                Some(Package::Entry { entry, address }) => {
                    let n = self.push(folder, entry, address)?;
                    if let Value::Object(fields) = &m.value {
                        let is_set = |key: &&str| truth(fields, key) != Some(false);
                        self.beside.is_changed |= CHANGED.iter().any(is_set);
                        if name.is_none() {
                            let key = &m.key;
                            self.beside.own.insert(folder, Own { key, fields });
                        }
                        self.note_marks(n, folder, fields);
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
                let slot = self
                    .beside
                    .places
                    .find(to)
                    .map(|f| self.beside.places.slot(f));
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
                self.beside.is_refused = true;
            }
            self.beside.places.set(folder, slot);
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
        let raw = text(o, "name")?.or(installed);
        let name = match raw {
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
        let checksum = text(o, "integrity").flatten();
        let raw = raw.unwrap_or_default();
        let address = Address::of(resolved, checksum, source, raw, &version);
        Some(Package::Entry {
            entry: LockEntry {
                name,
                version,
                source,
                flags: Some(flags(o)?),
                line: Some(m.line),
            },
            address,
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
                        None => self.skip_edges(parent),
                    }
                }
            }
            Some(_) => self.skip_edges(parent),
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
            Some(_) => return self.skip_edges(parent),
        };
        for m in members {
            let Value::Text(spec) = &m.value else {
                self.skip_edges(parent);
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
            let folder = self.beside.places.add_package(within, &m.key);
            let Value::Object(o) = &m.value else {
                self.beside.places.set(folder, Slot::Skipped);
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
                    self.beside.places.set(folder, Slot::Skipped);
                    self.skip_entry();
                }
                Some((entry, address)) => {
                    let n = self.push(folder, entry, address)?;
                    self.note_marks(n, folder, o);
                    if let Some(written) = &mut self.beside.written {
                        // An entry has a version that is text.
                        written.push(Written {
                            version: text(o, "version").flatten().unwrap_or(""),
                            from: text(o, "from").flatten(),
                        });
                    }
                    self.section(n, folder, o.get("requires"), |_| Some(EdgeKind::NotStated));
                }
            }
            // Also below an entry that was skipped.
            match o.get("dependencies") {
                None => {}
                Some(Value::Object(inner)) => self.nested(inner, folder)?,
                Some(_) => {
                    self.beside.lost = true;
                    self.skip_entry();
                }
            }
        }
        Ok(())
    }

    /// One entry of version 1. `None`: it is broken.
    fn nested_entry(
        &self,
        o: &'t Object<'t>,
        m: &'t Member<'t>,
    ) -> Option<(LockEntry, Address<'t>)> {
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
        // The address stands in the place of the version, but for a package of
        // a registry.
        let address = match source {
            EntrySource::Registry => text(o, "resolved").flatten(),
            _ => Some(stated),
        };
        let checksum = text(o, "integrity").flatten();
        let address = Address::of(address, checksum, source, name, version);
        let name = normalize_name(Ecosystem::Npm, name);
        if name_error(Ecosystem::Npm, &name).is_some() {
            return None;
        }
        let entry = LockEntry {
            name,
            version: version.to_string(),
            source,
            flags: Some(flags(o)?),
            line: Some(m.line),
        };
        Some((entry, address))
    }

    // ------------------------------------------------------------- edges

    /// The entries that have the checksum of another package or version. At
    /// most one of them can be right.
    fn note_checksums(&mut self) {
        let mut seen: HashMap<&str, u32> = HashMap::new();
        for (n, a) in (0u32..).zip(&self.beside.addresses) {
            let Some(checksum) = a.checksum else {
                continue;
            };
            self.beside.has_lone_checksum |= a.text.is_none();
            let first = *seen.entry(checksum).or_insert(n);
            let [a, b] = [first, n].map(|n| &self.draft.entries[n as usize]);
            if (&a.name, &a.version) != (&b.name, &b.version) {
                self.beside.has_wrong_checksum = true;
                self.draft.losses.lose_entries(LockReason::AddressMismatch);
            }
        }
    }

    /// Find the target of every stated dependency.
    fn edges(&mut self) {
        self.note_checksums();
        self.beside.places.finish();
        self.find_bundlers();
        let names: HashSet<String> = self.draft.entries.iter().map(|e| e.name.clone()).collect();
        let mut over_cap = false;
        let mut peers: Vec<(u32, &str)> = Vec::new();
        // The optional ones that are not there.
        let mut without: Vec<(u32, &str)> = Vec::new();
        let mut absent: HashSet<&str> = HashSet::new();
        let mut renamed: HashSet<u32> = HashSet::new();
        let stated = std::mem::take(&mut self.stated);
        for s in &stated {
            let landing = if over_cap {
                // No edges any more, but a package that the file lacks is
                // missing from the entries too, and shows without a walk.
                Landing::Nowhere
            } else {
                self.beside.places.walk(s.from, s.name, self.caps)
            };
            match landing {
                Landing::At(Slot::Entry(child)) => {
                    self.address(child, s.spec);
                    if self.has_another_name(s, child) {
                        renamed.insert(child);
                    }
                    self.beside.asked.push(Asked {
                        parent: s.parent,
                        child,
                        name: s.name,
                        spec: s.spec,
                        kind: s.kind,
                        as_it_is: self.is_taken_as_it_is(s, child),
                        came_along: self.in_bundle.contains(&child)
                            || self.locks_below.contains(&child),
                        is_in_bundle: self.in_bundle.contains(&child)
                            || self.in_bundle.contains(&s.parent),
                    });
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
                Landing::Nowhere if s.kind == EdgeKind::OptionalPeer => {
                    without.push((s.parent, s.name));
                }
                Landing::Nowhere => {
                    absent.insert(s.name);
                }
            }
            let may_be_absent = matches!(
                s.kind,
                EdgeKind::Optional | EdgeKind::Peer | EdgeKind::OptionalPeer
            );
            let is_gap = match landing {
                Landing::At(Slot::Entry(child)) => self.lacks_its_own(s, child),
                // npm leaves out what it needs, also for its development.
                Landing::Nowhere if self.is_outside(s.from) => {
                    matches!(
                        s.kind,
                        EdgeKind::Normal | EdgeKind::Optional | EdgeKind::Dev
                    )
                }
                Landing::Nowhere => !may_be_absent,
                _ => true,
            };
            // It passes over what a package brings along. Of the repository's own
            // packages the manifests say what they need: see [`join`].
            let is_looked_for = !matches!(landing, Landing::At(Slot::Entry(_)))
                && s.kind != EdgeKind::OptionalPeer
                && !self.beside.own.contains_key(&s.from)
                && !self.brings(s);
            self.beside.is_refused |= is_looked_for;
            if is_gap {
                self.beside.gaps.insert(s.parent);
            } else if s.kind == EdgeKind::Optional && landing == Landing::Nowhere {
                self.beside.without_optional.insert(s.parent);
            }
            if over_cap {
                self.draft.losses.lose_edges(LockReason::EdgeCap);
            } else if s.kind == EdgeKind::Peer && landing == Landing::Nowhere {
                peers.push((s.parent, s.name));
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
        // Here it is known which ones were asked for by their address: of those
        // the address is what counts, and the version is only a note.
        let entries = (0u32..)
            .zip(&self.draft.entries)
            .zip(&self.beside.addresses);
        let unconfirmed = entries.filter(|((_, e), a)| match a.tells {
            Tells::Same => false,
            Tells::Another => true,
            Tells::Nothing => e.source == EntrySource::Registry,
        });
        self.beside.unconfirmed = unconfirmed.map(|((n, _), _)| n).collect();
        self.beside.unconfirmed.extend(renamed);
        without.retain(|(_, name)| absent.contains(name));
        // Another dependency of the same name decides for a peer.
        let is_peer = |k| matches!(k, EdgeKind::Peer | EdgeKind::OptionalPeer);
        let by_others: HashSet<(u32, &str)> = match peers.is_empty() && without.is_empty() {
            true => HashSet::new(),
            false => {
                let others = stated.iter().filter(|s| !is_peer(s.kind));
                others.map(|s| (s.parent, s.name)).collect()
            }
        };
        let parents = |peers: Vec<(u32, &str)>| -> HashSet<u32> {
            let decide = peers.into_iter().filter(|p| !by_others.contains(p));
            decide.map(|(parent, _)| parent).collect()
        };
        self.beside.without_peer = parents(peers);
        self.beside.peer_can_come = parents(without);
    }

    /// Whether this is the folder of a package outside the project.
    fn is_outside(&self, folder: Folder) -> bool {
        let own = self.beside.own.get(&folder);
        own.is_some_and(|o| is_outside(o.key))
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
            && self.beside.addresses[n].bare == Some(without_fragment(spec))
        {
            self.draft.entries[n].source = EntrySource::Other;
        }
    }
}
