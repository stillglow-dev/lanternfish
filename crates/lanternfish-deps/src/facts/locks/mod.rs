//! Lockfile entries and the edges between them, for npm, yarn, pnpm and
//! Cargo: the types the readers fill and the store writes.
//!
//! Three things are kept apart, because they depend on different input:
//!
//! - A [`LockGraph`] is what a lockfile's **bytes** state: its entries (one
//!   per installed instance, not one per name and version) and its edges.
//!   It is stored once per `(blob, format)` and names no repository, ref or
//!   path.
//! - A [`LockOccurrence`] is one lockfile **in one snapshot**: its path,
//!   whether it was read there, and what depends on the files beside it.
//! - A [`LockModule`] says where one module of that snapshot **starts** in
//!   the graph, and whether its manifest still agrees with the lockfile.
//!
//! **States.** Entries, edges and starts each are read, partial or not
//! read, and a gap always has a reason. [`LockStatus`] holds only the
//! reasons and derives the states from them, so a layer that lost something
//! cannot claim to be read, and edges cannot claim more than their entries.
//!
//! The four readers are pure functions over bytes. No text from a lockfile
//! other than names and versions may enter a [`LockGraph`]: a source URL can
//! hold credentials, so only its kind is kept ([`EntrySource`]).

pub mod cargo;
pub(crate) mod join;
pub mod npm;
pub mod pnpm;
pub mod yarn;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::collections::hash_map::Entry;

use crate::model::{Ecosystem, ModuleIdx};

/// Version of the lock tables and of what fills them, stored as
/// `meta.bf_lock_version`. A graph without it, or with another value, has
/// no usable lock data, whatever tables it has
/// ([`super::store::has_lock_facts`]). 2: npm ranges are read by the steps of
/// npm, and an address that names another version or package than its entry
/// makes the entries partial. 3: Cargo's own order decides on its
/// pre-releases, which were in doubt. 4: npm, what npm 12 changes packages
/// with, checksums and copies that came along; Cargo, the version of a package
/// has to be the one in its entry. 5: npm, what npm 12 does not read or fetch
/// ([`StartsReason::DependsOnNpmVersion`]); Cargo, a new member without
/// dependencies, and features of a patch. 6: npm, a `.npmrc` that was not read
/// or not surely understood, strict settings, and addresses that are not plain;
/// Cargo, features below a patch, and a configuration that leads to another
/// one. 7: that beside the version order and the names of 3, which 4 to 6 were
/// made without; npm, settings that leave packages out
/// ([`StartsReason::OmittedBySettings`]), scripts of a folder, and a port that
/// need not be written; Cargo, an `include` of a file that need not be there.
/// 8: npm, `legacy-peer-deps`, copies of folders, settings that install nothing
/// or a part, and values as npm reads them; Cargo, a folder in the place of a
/// configuration or of a file that it includes.
/// 9: npm, copies of folders by how their path is written, a variable that need
/// not be there, and values that npm cannot use; Cargo, `paths`.
/// 10: npm, more of these values: an empty `cafile`, and a proxy, a `before`, a
/// `loglevel` or a `lockfile-version` that a version of npm refuses.
/// 11: npm, a variable in quotes that need not be there, and a `min-release-age`
/// that is a number for one of the two languages only.
/// 13: the rules of 11, in a graph of schema 9
/// ([`crate::store::SCHEMA_VERSION`]). 12 is left out: another change can have it.
pub const LOCK_VERSION: &str = "13";

/// Limits on hostile lockfiles. They apply per lockfile or per snapshot and
/// never per corpus, so one repository cannot use up another's. The byte,
/// file and nesting caps are [`crate::parser::Limits`]; the cap on a name is
/// [`crate::model::name_error`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockCaps {
    /// Entries per lockfile. More: no entries and no edges
    /// ([`LockReason::EntryCap`]).
    pub entries: usize,
    /// Edges per lockfile, `one_of` ones included. More: the entries are
    /// kept and no edges ([`LockReason::EdgeCap`]).
    pub edges: usize,
    /// Edges per snapshot. Every occurrence counts in full, also when its
    /// content is already stored; a file past it is not read there
    /// ([`LockReason::SnapshotBudget`]).
    pub snapshot_edges: usize,
    /// Loose rows per occurrence. More: none, and that occurrence's edges
    /// are not read ([`LockReason::LooseCap`]).
    pub loose: usize,
    /// Loose rows per snapshot, in path order; past it as for `loose`.
    pub snapshot_loose: usize,
    /// Bytes of a stated format version. Longer: not read, and the text is
    /// not stored ([`LockReason::UnsupportedVersion`]).
    pub format_version_bytes: usize,
    /// Bytes of one key: an npm path, a pnpm key, one yarn descriptor.
    /// Longer: the entry is skipped ([`LockReason::LinesSkipped`]).
    pub key_bytes: usize,
    /// Bytes of an entry's version. Longer: the entry is skipped
    /// ([`LockReason::LinesSkipped`]).
    pub version_bytes: usize,
    /// Candidates for one ambiguous edge. More: the edge is dangling.
    pub candidates: usize,
    /// Levels in one npm path walk. More: the edge is dangling.
    pub walk_levels: usize,
    /// Lookups in all npm path walks of one lockfile. More: no edges
    /// ([`LockReason::EdgeCap`]).
    pub walk_lookups: usize,
    /// Comparisons of a declared range with a locked version, for all
    /// modules of one lockfile. A long text counts for several. There are
    /// also no more than `candidates` for each declaration and entry. More:
    /// the declaration is not compared
    /// ([`StartsReason::DeclarationNotCompared`]).
    pub comparisons: usize,
}

impl LockCaps {
    /// The limits every build uses; tests pass smaller ones.
    pub const DEFAULT: LockCaps = LockCaps {
        entries: 100_000,
        edges: 500_000,
        snapshot_edges: 2_000_000,
        loose: 10_000,
        snapshot_loose: 50_000,
        format_version_bytes: 64,
        key_bytes: 4 * 1024,
        version_bytes: 256,
        candidates: 64,
        walk_levels: 128,
        walk_lookups: 20_000_000,
        comparisons: 1_000_000,
    };
}

impl Default for LockCaps {
    fn default() -> Self {
        LockCaps::DEFAULT
    }
}

/// Which tool wrote a lockfile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LockFormat {
    /// `package-lock.json`, `npm-shrinkwrap.json`.
    Npm,
    /// `yarn.lock`, classic and berry.
    Yarn,
    /// `pnpm-lock.yaml`.
    Pnpm,
    /// `Cargo.lock`.
    Cargo,
    /// Bun's lockfile. It has no reader: only ever an occurrence that is
    /// [`LockReason::FormatNotParsed`].
    Bun,
}

impl LockFormat {
    /// Every format.
    pub const ALL: [LockFormat; 5] = [
        LockFormat::Npm,
        LockFormat::Yarn,
        LockFormat::Pnpm,
        LockFormat::Cargo,
        LockFormat::Bun,
    ];

    /// Stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            LockFormat::Npm => "npm",
            LockFormat::Yarn => "yarn",
            LockFormat::Pnpm => "pnpm",
            LockFormat::Cargo => "cargo",
            LockFormat::Bun => "bun",
        }
    }

    /// The format with this stored name.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|f| f.as_str() == name)
    }

    /// The ecosystem of the packages it lists.
    pub fn ecosystem(self) -> Ecosystem {
        match self {
            LockFormat::Npm | LockFormat::Yarn | LockFormat::Pnpm | LockFormat::Bun => {
                Ecosystem::Npm
            }
            LockFormat::Cargo => Ecosystem::Cargo,
        }
    }
}

/// How much of a layer (entries, edges or starts) is known. Ordered from
/// best to worst.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LockState {
    /// All of it.
    Read,
    /// Some of it: what is there is stated, but something is missing.
    Partial,
    /// None of it.
    NotRead,
}

impl LockState {
    /// Every state.
    pub const ALL: [LockState; 3] = [LockState::Read, LockState::Partial, LockState::NotRead];

    /// Stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            LockState::Read => "read",
            LockState::Partial => "partial",
            LockState::NotRead => "not_read",
        }
    }

    /// The state with this stored name.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.as_str() == name)
    }
}

/// Why entries or edges are not read in full.
///
/// The order is the precedence: of several reasons the first is stored.
/// Every reason that loses a whole layer comes before every reason that
/// loses a part, so the first reason also decides the state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LockReason {
    /// The build was told not to index this file's content.
    ExcludedByConfig,
    /// The file is larger than the lockfile cap.
    SizeCap,
    /// The snapshot's budget of bytes, files or edges was used up.
    SnapshotBudget,
    /// The blob listed in the tree could not be read.
    MissingBlob,
    /// The path is a symbolic link. It is not followed: its target may be
    /// outside the repository, or a file that must not be read.
    Symlink,
    /// The file or its path is not UTF-8.
    NotUtf8,
    /// No reader for this format.
    FormatNotParsed,
    /// A pnpm lockfile for one branch (`pnpm-lock.<branch>.yaml`), which
    /// pnpm uses only when a setting is on.
    BranchLockfile,
    /// Nested deeper than the cap.
    DepthCap,
    /// Not valid for its format.
    ParseError,
    /// A format version that no reader accepts, or none stated where the
    /// format needs one.
    UnsupportedVersion,
    /// More entries than [`LockCaps::entries`].
    EntryCap,
    /// Edges only: more than [`LockCaps::edges`] or
    /// [`LockCaps::walk_lookups`].
    EdgeCap,
    /// Edges only: more loose rows than the caps allow.
    LooseCap,
    /// Edges only: the file does not state them (an old npm lockfile).
    EdgesNotStated,
    /// An entry or a line was skipped.
    LinesSkipped,
    /// A stated edge has no target in the file.
    Dangling,
    /// The address of an entry names another package or another version than
    /// the entry. What is installed is what is at the address, so it is not
    /// known which of the two is right. Or two packages have one checksum, so
    /// that one of them is another one than is stated.
    AddressMismatch,
    /// Edges only: the file that states yarn's `resolutions` could not be
    /// read.
    OverridesNotRead,
    /// Edges only: an override may have exchanged a parent or a child.
    Overrides,
    /// Edges only: a package needs a workspace member, which yarn classic
    /// leaves out of the file.
    MemberEdge,
    /// Edges only: yarn berry adds edges that the file does not state.
    ExtensionsNotStated,
}

impl LockReason {
    /// Every reason, in order of precedence.
    pub const ALL: [LockReason; 22] = [
        LockReason::ExcludedByConfig,
        LockReason::SizeCap,
        LockReason::SnapshotBudget,
        LockReason::MissingBlob,
        LockReason::Symlink,
        LockReason::NotUtf8,
        LockReason::FormatNotParsed,
        LockReason::BranchLockfile,
        LockReason::DepthCap,
        LockReason::ParseError,
        LockReason::UnsupportedVersion,
        LockReason::EntryCap,
        LockReason::EdgeCap,
        LockReason::LooseCap,
        LockReason::EdgesNotStated,
        LockReason::LinesSkipped,
        LockReason::Dangling,
        LockReason::AddressMismatch,
        LockReason::OverridesNotRead,
        LockReason::Overrides,
        LockReason::MemberEdge,
        LockReason::ExtensionsNotStated,
    ];

    /// Stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            LockReason::ExcludedByConfig => "excluded_by_config",
            LockReason::SizeCap => "size_cap",
            LockReason::SnapshotBudget => "snapshot_budget",
            LockReason::MissingBlob => "missing_blob",
            LockReason::Symlink => "symlink",
            LockReason::NotUtf8 => "not_utf8",
            LockReason::FormatNotParsed => "format_not_parsed",
            LockReason::BranchLockfile => "branch_lockfile",
            LockReason::DepthCap => "depth_cap",
            LockReason::ParseError => "parse_error",
            LockReason::UnsupportedVersion => "unsupported_version",
            LockReason::EntryCap => "entry_cap",
            LockReason::EdgeCap => "edge_cap",
            LockReason::LooseCap => "loose_cap",
            LockReason::EdgesNotStated => "edges_not_stated",
            LockReason::LinesSkipped => "lines_skipped",
            LockReason::Dangling => "dangling",
            LockReason::AddressMismatch => "address_mismatch",
            LockReason::OverridesNotRead => "overrides_not_read",
            LockReason::Overrides => "overrides",
            LockReason::MemberEdge => "member_edge",
            LockReason::ExtensionsNotStated => "extensions_not_stated",
        }
    }

    /// The reason with this stored name.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.as_str() == name)
    }

    /// The state of a layer whose first reason this is: a part is missing
    /// ([`LockState::Partial`]) or all of it ([`LockState::NotRead`]).
    pub fn state(self) -> LockState {
        match self {
            LockReason::ExcludedByConfig
            | LockReason::SizeCap
            | LockReason::SnapshotBudget
            | LockReason::MissingBlob
            | LockReason::Symlink
            | LockReason::NotUtf8
            | LockReason::FormatNotParsed
            | LockReason::BranchLockfile
            | LockReason::DepthCap
            | LockReason::ParseError
            | LockReason::UnsupportedVersion
            | LockReason::EntryCap
            | LockReason::EdgeCap
            | LockReason::LooseCap
            | LockReason::EdgesNotStated => LockState::NotRead,
            LockReason::LinesSkipped
            | LockReason::Dangling
            | LockReason::AddressMismatch
            | LockReason::OverridesNotRead
            | LockReason::Overrides
            | LockReason::MemberEdge
            | LockReason::ExtensionsNotStated => LockState::Partial,
        }
    }

    /// Whether it can only concern edges. Given for entries it still marks
    /// them incomplete, so a mistake never reads as complete.
    pub fn edges_only(self) -> bool {
        matches!(
            self,
            LockReason::EdgeCap
                | LockReason::LooseCap
                | LockReason::EdgesNotStated
                | LockReason::OverridesNotRead
                | LockReason::Overrides
                | LockReason::MemberEdge
                | LockReason::ExtensionsNotStated
        )
    }
}

/// What is known of a lockfile's entries and edges, and why not more. Used
/// for the bytes alone ([`LockGraph::status`]) and for one occurrence
/// ([`LockOccurrence::status`]).
///
/// It has no default on purpose: whoever says "read" writes
/// [`LockStatus::READ`], and a stored value that is not understood
/// ([`LockStatus::from_columns`]) cannot turn into it by accident.
///
/// Losses are only ever added. Whatever makes the entries incomplete also
/// makes the edges incomplete: a missing entry has missing edges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LockStatus {
    entries: Option<LockReason>,
    edges: Option<LockReason>,
}

/// `why` where nothing is kept. A reason that loses only a part would leave
/// a state that says some of it is there, and one that concerns only edges
/// does not say why the entries are gone.
fn whole(why: LockReason) -> LockReason {
    if why.state() == LockState::NotRead && !why.edges_only() {
        why
    } else {
        LockReason::ParseError
    }
}

/// The first of two reasons in order of precedence.
fn first(a: Option<LockReason>, b: Option<LockReason>) -> Option<LockReason> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

impl LockStatus {
    /// Entries and edges are both read in full.
    pub const READ: LockStatus = LockStatus {
        entries: None,
        edges: None,
    };

    /// Entries are missing for this reason, and with them edges.
    pub fn lose_entries(&mut self, why: LockReason) {
        self.entries = first(self.entries, Some(why));
        self.lose_edges(why);
    }

    /// Edges are missing for this reason; the entries are not affected.
    pub fn lose_edges(&mut self, why: LockReason) {
        self.edges = first(self.edges, Some(why));
    }

    /// The worse of the two, for entries and for edges.
    #[must_use]
    pub fn worse(self, other: LockStatus) -> LockStatus {
        LockStatus {
            entries: first(self.entries, other.entries),
            edges: first(self.edges, other.edges),
        }
    }

    /// State of the entries.
    pub fn entries_state(self) -> LockState {
        self.entries.map_or(LockState::Read, LockReason::state)
    }

    /// State of the edges, never better than that of the entries.
    pub fn edges_state(self) -> LockState {
        self.edges.map_or(LockState::Read, LockReason::state)
    }

    /// Why the entries are not all read; `None` exactly when they are.
    pub fn entries_reason(self) -> Option<LockReason> {
        self.entries
    }

    /// Why the edges are not all read; `None` exactly when they are. When
    /// the entries are not read this is their reason.
    pub fn edges_reason(self) -> Option<LockReason> {
        self.edges
    }

    /// The status stored as `entries_state, entries_reason, edges_state,
    /// edges_reason`. `None` when the four do not belong together or a name
    /// is unknown: treat that as not read.
    pub fn from_columns(
        entries_state: &str,
        entries_reason: Option<&str>,
        edges_state: &str,
        edges_reason: Option<&str>,
    ) -> Option<LockStatus> {
        let reason = |r: Option<&str>| match r {
            None => Some(None),
            Some(r) => LockReason::from_name(r).map(Some),
        };
        let s = LockStatus {
            entries: reason(entries_reason)?,
            edges: reason(edges_reason)?,
        };
        (s.entries_state().as_str() == entries_state
            && s.edges_state().as_str() == edges_state
            && first(s.entries, s.edges) == s.edges)
            .then_some(s)
    }
}

/// Where an entry comes from. Only the kind is kept, never a URL.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EntrySource {
    /// A package registry.
    #[default]
    Registry,
    /// This repository or a path beside it: a workspace member, an
    /// importer, a path or `file:` package. Its name is not a registry
    /// coordinate, so it never answers a question about one.
    Local,
    /// A git repository.
    Git,
    /// Anything else: a tarball URL, a pnpm runtime or a crate that pnpm
    /// built.
    Other,
}

impl EntrySource {
    /// Every source.
    pub const ALL: [EntrySource; 4] = [
        EntrySource::Registry,
        EntrySource::Local,
        EntrySource::Git,
        EntrySource::Other,
    ];

    /// Stored value (`bf_lock_entry.src`); `None` is stored as NULL.
    pub fn code(self) -> Option<i64> {
        match self {
            EntrySource::Registry => None,
            EntrySource::Local => Some(1),
            EntrySource::Git => Some(2),
            EntrySource::Other => Some(3),
        }
    }

    /// The source with this stored value. The outer `None`: unknown value.
    pub fn from_code(code: Option<i64>) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.code() == code)
    }
}

/// Bits of [`LockEntry::flags`], as the lockfile states them.
pub mod flag {
    /// Only development dependencies need it.
    pub const DEV: u32 = 1;
    /// Only optional dependencies need it.
    pub const OPTIONAL: u32 = 2;
    /// Only peer dependencies need it.
    pub const PEER: u32 = 4;
    /// One of the package manager's own tools (pnpm's first document).
    pub const TOOL: u32 = 8;
    /// Needed by a development dependency and by an optional one, so
    /// neither [`DEV`] nor [`OPTIONAL`] alone is true.
    pub const DEV_OPTIONAL: u32 = 16;
    /// Cargo `replace`: listed, but another entry is built instead.
    pub const REPLACED: u32 = 32;
}

/// One installed instance. Its ordinal is its index in
/// [`LockGraph::entries`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LockEntry {
    /// The coordinate's name, normalised as in [`crate::model::Coordinate`]:
    /// the target of an alias, never the alias. For a pnpm importer its
    /// path. `""` when a local entry states no name: never the name of a
    /// folder, which belongs to one occurrence.
    pub name: String,
    /// `""` when not stated.
    pub version: String,
    /// Where it comes from.
    pub source: EntrySource,
    /// Bits of [`flag`]. `None` when the format states none for its
    /// entries.
    ///
    /// Whether a bit that is not set means "no" depends on the format:
    ///
    /// | Format | [`flag::DEV`] |
    /// |---|---|
    /// | npm | stated by leaving the field out: an ordinary entry is `Some(0)`, never `None`, and is not a development dependency |
    /// | pnpm 5.x, 6.0 | stated for every entry: `Some(0)` as for npm |
    /// | pnpm 9.0 | not stated: the scope is unknown, also with other bits set |
    /// | yarn, Cargo | not stated: as pnpm 9.0 |
    ///
    /// So `Some(flag::REPLACED)` on a Cargo entry leaves the scope unknown,
    /// as `None` does, and for pnpm `bf_lock.format_version` decides.
    pub flags: Option<u32>,
    /// Line in the lockfile (1-based).
    pub line: Option<u32>,
}

/// What kind of dependency an edge is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EdgeKind {
    /// A normal dependency.
    Normal,
    /// An optional one.
    Optional,
    /// A peer dependency.
    Peer,
    /// A development dependency of a local package.
    Dev,
    /// The format does not tell.
    NotStated,
    /// A peer dependency marked optional: it does not explain why the
    /// package is installed.
    OptionalPeer,
}

impl EdgeKind {
    /// Every kind.
    pub const ALL: [EdgeKind; 6] = [
        EdgeKind::Normal,
        EdgeKind::Optional,
        EdgeKind::Peer,
        EdgeKind::Dev,
        EdgeKind::NotStated,
        EdgeKind::OptionalPeer,
    ];

    /// Stored value. 5 is [`StartKind::Own`] and 8 is added for `one_of`.
    pub fn code(self) -> i64 {
        match self {
            EdgeKind::Normal => 0,
            EdgeKind::Optional => 1,
            EdgeKind::Peer => 2,
            EdgeKind::Dev => 3,
            EdgeKind::NotStated => 4,
            EdgeKind::OptionalPeer => 6,
        }
    }

    /// The kind with this stored value.
    pub fn from_code(code: i64) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.code() == code)
    }
}

/// Added to [`EdgeKind::code`] for an edge that is [`LockEdge::one_of`].
const ONE_OF: i64 = 8;

/// `parent` depends on `child`. Both are ordinals in
/// [`LockGraph::entries`]. The field order is the order of the stored key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LockEdge {
    /// The entry depended on.
    pub child: u32,
    /// The entry that depends on it.
    pub parent: u32,
    /// What kind of dependency.
    pub kind: EdgeKind,
    /// The file does not decide the target: this child is one of several
    /// that the parent may use.
    pub one_of: bool,
}

impl LockEdge {
    /// Stored value of kind and `one_of` (`bf_lock_edge.kind`).
    pub fn kind_code(self) -> i64 {
        self.kind.code() + if self.one_of { ONE_OF } else { 0 }
    }

    /// Kind and `one_of` from the stored value.
    pub fn from_kind_code(code: i64) -> Option<(EdgeKind, bool)> {
        let one_of = code >= ONE_OF;
        let kind = EdgeKind::from_code(if one_of { code - ONE_OF } else { code })?;
        Some((kind, one_of))
    }
}

/// A graph while a reader fills it.
///
/// It becomes a [`LockGraph`] only when the reader says how it ended:
/// [`LockDraft::read_to_end`], or [`LockDraft::stopped`] with a reason. So
/// an early return cannot pass for a lockfile that was read and has nobody
/// in it.
#[derive(Debug, Clone)]
pub struct LockDraft {
    /// Which reader reads it.
    pub format: LockFormat,
    /// The format version as the file states it.
    pub format_version: Option<String>,
    /// What was lost on the way.
    pub losses: LockStatus,
    /// See [`LockGraph::skipped`].
    pub skipped: u64,
    /// See [`LockGraph::dangling`].
    pub dangling: u64,
    /// See [`LockGraph::entries`].
    pub entries: Vec<LockEntry>,
    /// See [`LockGraph::edges`]; in any order, repeats allowed.
    pub edges: Vec<LockEdge>,
}

impl LockDraft {
    /// Nothing read yet.
    pub fn new(format: LockFormat, format_version: Option<String>) -> Self {
        LockDraft {
            format,
            format_version,
            losses: LockStatus::READ,
            skipped: 0,
            dangling: 0,
            entries: Vec::new(),
            edges: Vec::new(),
        }
    }

    /// The reader gave up: nothing is kept. `why` is a reason that loses
    /// the entries; for any other the graph says [`LockReason::ParseError`].
    ///
    /// Not for a reader that passed the edge cap: the entries stay. It gives
    /// [`LockReason::EdgeCap`] to [`LockStatus::lose_edges`] on
    /// [`LockDraft::losses`], reads the remaining entries and ends with
    /// [`LockDraft::read_to_end`].
    pub fn stopped(mut self, why: LockReason, caps: &LockCaps) -> LockGraph {
        self.losses.lose_entries(whole(why));
        self.read_to_end(caps)
    }

    /// The reader saw the whole file. The graph is read, less what
    /// [`LockDraft::losses`] says and what the caps take.
    ///
    /// This puts it in its stored form: it applies the caps, drops what is
    /// not read, and sorts the edges without repeats. A cap drops the whole
    /// layer: a list cut at the cap would depend on file order and look
    /// complete. It bounds what is stored, not the work of a reader, which
    /// has to stop by itself once it passes a cap.
    pub fn read_to_end(self, caps: &LockCaps) -> LockGraph {
        let mut g = LockGraph {
            format: self.format,
            format_version: self.format_version,
            status: self.losses,
            skipped: self.skipped,
            dangling: self.dangling,
            entries: self.entries,
            edges: self.edges,
        };
        g.settle(caps);
        g
    }
}

/// What the bytes of one lockfile state, whoever has them. Two occurrences
/// of the same bytes and format must give equal graphs, so nothing here may
/// come from a path, a manifest or another file. Made by [`LockDraft`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockGraph {
    /// Which reader read it.
    pub format: LockFormat,
    /// The format version as the file states it.
    pub format_version: Option<String>,
    status: LockStatus,
    /// Entries or lines skipped.
    pub skipped: u64,
    /// Stated edges with no target in the file. For yarn classic, not those
    /// whose key is missing: the bytes cannot tell a missing package from
    /// one the file leaves out, so such an edge is an [`OpenEdge`] instead.
    pub dangling: u64,
    /// Installed instances, in file order.
    pub entries: Vec<LockEntry>,
    /// Edges between them, sorted; may contain cycles.
    pub edges: Vec<LockEdge>,
}

impl LockGraph {
    /// What is known, from the bytes alone.
    pub fn status(&self) -> LockStatus {
        self.status
    }

    /// See [`LockDraft::read_to_end`].
    fn settle(&mut self, caps: &LockCaps) {
        if self
            .format_version
            .as_ref()
            .is_some_and(|v| v.len() > caps.format_version_bytes)
        {
            self.format_version = None;
            self.status.lose_entries(LockReason::UnsupportedVersion);
        }
        if self.entries.len() > caps.entries {
            self.status.lose_entries(LockReason::EntryCap);
        }
        if self.status.entries_state() == LockState::NotRead {
            self.entries = Vec::new();
            self.edges = Vec::new();
            return;
        }
        // A reader names only entries it made. An edge that does not would
        // point at nothing, so it is counted instead of stored.
        let n = self.entries.len();
        let stated = self.edges.len();
        self.edges
            .retain(|e| (e.child as usize) < n && (e.parent as usize) < n);
        let lost = stated - self.edges.len();
        if lost > 0 {
            self.dangling = self.dangling.saturating_add(lost as u64);
            self.status.lose_edges(LockReason::Dangling);
        }
        self.edges.sort_unstable();
        self.edges.dedup();
        if self.edges.len() > caps.edges {
            self.status.lose_edges(LockReason::EdgeCap);
        }
        if self.status.edges_state() == LockState::NotRead {
            self.edges = Vec::new();
        }
    }

    /// BLAKE3 over everything the graph holds. Equal graphs, and only
    /// those, have equal digests.
    pub fn digest(&self) -> [u8; 32] {
        fn text(h: &mut blake3::Hasher, s: &str) {
            h.update(&(s.len() as u64).to_le_bytes());
            h.update(s.as_bytes());
        }
        fn opt_text(h: &mut blake3::Hasher, s: Option<&str>) {
            h.update(&[u8::from(s.is_some())]);
            text(h, s.unwrap_or(""));
        }
        fn opt_num(h: &mut blake3::Hasher, n: Option<u32>) {
            h.update(&[u8::from(n.is_some())]);
            h.update(&n.unwrap_or(0).to_le_bytes());
        }
        let mut h = blake3::Hasher::new();
        text(&mut h, self.format.as_str());
        opt_text(&mut h, self.format_version.as_deref());
        opt_text(&mut h, self.status.entries.map(LockReason::as_str));
        opt_text(&mut h, self.status.edges.map(LockReason::as_str));
        h.update(&self.skipped.to_le_bytes());
        h.update(&self.dangling.to_le_bytes());
        h.update(&(self.entries.len() as u64).to_le_bytes());
        for e in &self.entries {
            text(&mut h, &e.name);
            text(&mut h, &e.version);
            h.update(&e.source.code().unwrap_or(0).to_le_bytes());
            opt_num(&mut h, e.flags);
            opt_num(&mut h, e.line);
        }
        h.update(&(self.edges.len() as u64).to_le_bytes());
        for e in &self.edges {
            h.update(&e.child.to_le_bytes());
            h.update(&e.parent.to_le_bytes());
            h.update(&e.kind_code().to_le_bytes());
        }
        *h.finalize().as_bytes()
    }
}

/// An edge that yarn classic states and whose key the file does not have.
///
/// Classic leaves out a pattern that a workspace member satisfies, so the
/// bytes alone cannot say whether a package is missing. The edge changes
/// neither [`LockGraph::status`] nor [`LockGraph::dangling`] and has no
/// `one_of` link: the graph is shared, and the members are not. Each
/// occurrence judges it ([`LockOccurrence::judged`]).
///
/// It is never stored: the range can be a URL that holds credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenEdge {
    /// Ordinal of the entry that states it.
    pub parent: u32,
    /// The name in the key, which can be an alias.
    pub name: String,
    /// The range as stated.
    pub range: String,
    /// Whether the file has an entry with another key of this name.
    pub name_has_entry: bool,
}

/// What a reader returns: the graph, and beside it what only an occurrence
/// can settle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockReading {
    graph: LockGraph,
    open: Option<Vec<OpenEdge>>,
}

impl LockReading {
    /// A graph and **every** open edge the reader met. An empty list says
    /// that there is none: one that a reader drops cannot be noticed later,
    /// and the lockfile would read as complete. Open edges count towards
    /// [`LockCaps::edges`] while reading.
    pub fn new(graph: LockGraph, open: Vec<OpenEdge>) -> Self {
        LockReading {
            graph,
            open: Some(open),
        }
    }

    /// The open edges; `None` when the reader did not say.
    pub fn open(&self) -> Option<&[OpenEdge]> {
        self.open.as_deref()
    }
}

/// For the formats that have no open edges. A yarn graph says nothing about
/// them by itself, and then never becomes an occurrence that is read: a
/// yarn reader, berry included, uses [`LockReading::new`].
///
/// A classic reader that stopped collecting them, because it passed
/// [`LockCaps::edges`], uses this one too: the edges it has not seen may
/// show that a package is missing.
impl From<LockGraph> for LockReading {
    fn from(graph: LockGraph) -> Self {
        let open = (graph.format != LockFormat::Yarn).then(Vec::new);
        LockReading { graph, open }
    }
}

/// The content of an occurrence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockContent {
    /// Not read in this snapshot, whatever another snapshot that has the
    /// same blob did (`bf_lockfile.lock_id` is NULL).
    NotRead,
    /// Read, and still in memory.
    Graph(Box<LockGraph>),
    /// Read and handed to the store.
    Stored {
        /// Its `bf_lock.id`. Never output: it depends on every snapshot of
        /// the build, hidden ones included.
        lock_id: i64,
        /// Edges it holds, for [`LockCaps::snapshot_edges`].
        edges: u64,
        /// [`LockGraph::digest`], to compare two extractions.
        digest: [u8; 32],
    },
}

/// One entry of a loose group (yarn): the parents of the entries in a group
/// may be exchanged, because `resolutions` can have redirected them. A group
/// has two entries or more.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LockLoose {
    /// Ordinal of the entry.
    pub entry: u32,
    /// Ordinal of the loose name within this occurrence.
    pub group: u32,
}

/// Why a start is a start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StartKind {
    /// The module's own entry. Its direct dependencies are that entry's
    /// children.
    Own,
    /// A direct dependency of the module, where the format has no entry for
    /// the module itself (yarn classic, npm v1).
    Direct(EdgeKind),
}

impl StartKind {
    /// Stored value (`bf_lock_root.kind`).
    pub fn code(self) -> i64 {
        match self {
            StartKind::Own => 5,
            StartKind::Direct(k) => k.code(),
        }
    }

    /// The kind with this stored value.
    pub fn from_code(code: i64) -> Option<Self> {
        if code == StartKind::Own.code() {
            return Some(StartKind::Own);
        }
        EdgeKind::from_code(code).map(StartKind::Direct)
    }
}

/// Where a module enters the graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LockStart {
    /// Ordinal of the entry.
    pub entry: u32,
    /// The module's own entry or a direct dependency.
    pub kind: StartKind,
}

/// Why a module's starts are known only in part.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StartsReason {
    /// The manifest was not read in full.
    ManifestNotRead,
    /// Manifest and lockfile disagree: the module's own, or that of another
    /// package that the lockfile holds.
    StaleLockfile,
    /// Something that decides on the lockfile's content cannot be compared,
    /// or was not read.
    DeclarationNotCompared,
    /// Something that the module reaches needs a package that the lockfile
    /// does not have, or has in a form that is not read.
    PackageMissing,
    /// npm: the module reaches a package whose address names another version or
    /// package than its entry, or has a form that does not tell. npm installs
    /// what is at the address. Or a package has a checksum and no address, two
    /// have one checksum, or one that came in the archive of another has a name
    /// that nobody asks for.
    VersionNotConfirmed,
    /// npm: a package needs a peer that is not installed. npm can have been
    /// told to leave peers out, and installs it once it is not. Or an optional
    /// peer is not there, and something else can bring it.
    PeerNotInstalled,
    /// npm: a package is installed that nothing in the lockfile leads to, so
    /// it is not known who needs it.
    PackageNotReached,
    /// npm: something that is reached has an optional dependency without an
    /// entry in the lockfile. npm lists one also for another platform, but
    /// can lose it when it locks again beside a `node_modules`. All that is
    /// there agrees.
    OptionalNotRecorded,
    /// npm: the versions of npm do not agree on the lockfile. npm 12 does not
    /// read `npm-shrinkwrap.json`, and does not fetch from a git repository or
    /// from outside the registry unless it is told to; older versions do. Or
    /// the project has a strict setting that only newer ones know, or one for
    /// peers or folders, or a variable, that they go by in another way. All that can be compared
    /// agrees.
    DependsOnNpmVersion,
    /// npm: the `.npmrc` of the project says that dependencies for development,
    /// optional ones or peers are not installed (`omit`, `production`,
    /// `legacy-peer-deps`, `install-links`), and something asks for such a one, or
    /// that nothing is installed or only a part of the workspace. All that can be compared
    /// agrees, and npm installs less than the lockfile has.
    OmittedBySettings,
    /// npm: the module reaches a package through a version 1 lockfile, which
    /// does not say which peers a package needs. So one that is missing
    /// cannot be seen. All that can be compared agrees.
    PeersNotRecorded,
    /// Cargo: a crate from outside the repository is used, or a package of the
    /// repository of which such a crate can turn features on through a patch.
    /// A `Cargo.lock` does not say for which features it was made. Others can
    /// need more packages. All that can be compared agrees.
    FeaturesNotRecorded,
}

impl StartsReason {
    /// Every reason, in order of precedence.
    pub const ALL: [StartsReason; 12] = [
        StartsReason::ManifestNotRead,
        StartsReason::StaleLockfile,
        StartsReason::DeclarationNotCompared,
        StartsReason::PackageMissing,
        StartsReason::VersionNotConfirmed,
        StartsReason::PeerNotInstalled,
        StartsReason::PackageNotReached,
        StartsReason::OptionalNotRecorded,
        StartsReason::DependsOnNpmVersion,
        StartsReason::OmittedBySettings,
        StartsReason::PeersNotRecorded,
        StartsReason::FeaturesNotRecorded,
    ];

    /// Stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            StartsReason::ManifestNotRead => "manifest_not_read",
            StartsReason::StaleLockfile => "stale_lockfile",
            StartsReason::DeclarationNotCompared => "declaration_not_compared",
            StartsReason::PackageMissing => "package_missing",
            StartsReason::VersionNotConfirmed => "version_not_confirmed",
            StartsReason::PeerNotInstalled => "peer_not_installed",
            StartsReason::PackageNotReached => "package_not_reached",
            StartsReason::OptionalNotRecorded => "optional_not_recorded",
            StartsReason::DependsOnNpmVersion => "depends_on_npm_version",
            StartsReason::OmittedBySettings => "omitted_by_settings",
            StartsReason::PeersNotRecorded => "peers_not_recorded",
            StartsReason::FeaturesNotRecorded => "features_not_recorded",
        }
    }

    /// The reason with this stored name.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.as_str() == name)
    }
}

/// Whether a module's starts are known (`bf_lock_module.roots_state` and
/// `reason`). Only the pairs that can occur can be written down.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StartsState {
    /// All of them, and every manifest that decides on the lockfile's
    /// content agrees with it.
    Read,
    /// Some of them.
    Partial(StartsReason),
    /// None: the lockfile has no entry for the module
    /// (`not_read`, `stale_lockfile`).
    NoOwnEntry,
    /// None: the lockfile's entries are not read (`not_read` and no reason;
    /// the lockfile's own row says why).
    LockfileNotRead,
}

impl StartsState {
    /// Stored state.
    pub fn state(self) -> LockState {
        match self {
            StartsState::Read => LockState::Read,
            StartsState::Partial(_) => LockState::Partial,
            StartsState::NoOwnEntry | StartsState::LockfileNotRead => LockState::NotRead,
        }
    }

    /// Stored reason.
    pub fn reason(self) -> Option<StartsReason> {
        match self {
            StartsState::Read | StartsState::LockfileNotRead => None,
            StartsState::Partial(r) => Some(r),
            StartsState::NoOwnEntry => Some(StartsReason::StaleLockfile),
        }
    }

    /// The one that decides when both apply: the order in which the join
    /// looks for them.
    fn first(self, other: StartsState) -> StartsState {
        let rank = |s: StartsState| match s {
            StartsState::Partial(StartsReason::ManifestNotRead) => 0,
            StartsState::LockfileNotRead => 1,
            StartsState::NoOwnEntry => 2,
            StartsState::Partial(StartsReason::StaleLockfile) => 3,
            StartsState::Partial(StartsReason::DeclarationNotCompared) => 4,
            StartsState::Partial(StartsReason::PackageMissing) => 5,
            StartsState::Partial(StartsReason::VersionNotConfirmed) => 6,
            StartsState::Partial(StartsReason::PeerNotInstalled) => 7,
            StartsState::Partial(StartsReason::PackageNotReached) => 8,
            StartsState::Partial(StartsReason::OptionalNotRecorded) => 9,
            StartsState::Partial(StartsReason::DependsOnNpmVersion) => 10,
            StartsState::Partial(StartsReason::OmittedBySettings) => 11,
            StartsState::Partial(StartsReason::PeersNotRecorded) => 12,
            StartsState::Partial(StartsReason::FeaturesNotRecorded) => 13,
            StartsState::Read => 14,
        };
        if rank(other) < rank(self) {
            other
        } else {
            self
        }
    }

    /// The value stored as `state, reason`. `None` when the two do not
    /// belong together or a name is unknown: treat that as not read.
    pub fn from_columns(state: &str, reason: Option<&str>) -> Option<Self> {
        let reason = match reason {
            None => None,
            Some(r) => Some(StartsReason::from_name(r)?),
        };
        match (LockState::from_name(state)?, reason) {
            (LockState::Read, None) => Some(StartsState::Read),
            (LockState::Partial, Some(r)) => Some(StartsState::Partial(r)),
            (LockState::NotRead, Some(StartsReason::StaleLockfile)) => {
                Some(StartsState::NoOwnEntry)
            }
            (LockState::NotRead, None) => Some(StartsState::LockfileNotRead),
            _ => None,
        }
    }
}

/// A module whose lockfile in force is the occurrence that holds this.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockModule {
    /// The module, in the same [`crate::ParseOutput`]. A module appears
    /// under one occurrence at most.
    pub module: ModuleIdx,
    /// Whether its starts are known.
    pub state: StartsState,
    /// Where it enters the graph. May be empty although the state is
    /// [`StartsState::Read`]: a module that declares nothing, or only
    /// members of its workspace.
    pub starts: Vec<LockStart>,
}

/// One lockfile in one snapshot. Every recognised lockfile has one, read or
/// not, and whether a module uses it or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockOccurrence {
    /// Path relative to the root tree.
    pub path: String,
    /// Blob id.
    pub blob_oid: String,
    /// Format, from the file's name.
    pub format: LockFormat,
    /// What was read.
    pub content: LockContent,
    /// What is known in this snapshot: never better than the graph's own
    /// status.
    pub status: LockStatus,
    /// Entries whose parents may be exchanged (yarn).
    pub loose: Vec<LockLoose>,
    /// The modules it is in force for.
    pub modules: Vec<LockModule>,
}

impl LockOccurrence {
    /// A lockfile that was read; the status starts as the graph's own.
    ///
    /// Open edges are not judged here. Each then counts as a package that
    /// is missing, so entries and edges are at best partial
    /// ([`LockReason::Dangling`]): a caller that forgets
    /// [`LockOccurrence::judged`] never gets a lockfile that is read. The
    /// same holds when the reader did not say whether there are any.
    pub fn read(path: String, blob_oid: String, reading: impl Into<LockReading>) -> Self {
        let LockReading { graph, open } = reading.into();
        let mut status = graph.status;
        if open.is_none_or(|o| !o.is_empty()) {
            status.lose_entries(LockReason::Dangling);
        }
        Self::with_status(path, blob_oid, graph, status)
    }

    /// A lockfile that was read, with every open edge settled.
    /// `is_member` says whether a member of the workspace at the lockfile's
    /// directory has the edge's name and satisfies its range.
    ///
    /// | A member satisfies it | The name has entries | Result |
    /// |---|---|---|
    /// | yes | either | edges [`LockReason::MemberEdge`] |
    /// | no | yes | edges [`LockReason::Overrides`] |
    /// | no | no | entries and edges [`LockReason::Dangling`] |
    ///
    /// Edges that the reader did not hand over cannot be judged, so without
    /// a list the result is that of [`LockOccurrence::read`].
    pub fn judged(
        path: String,
        blob_oid: String,
        reading: LockReading,
        mut is_member: impl FnMut(&OpenEdge) -> bool,
    ) -> Self {
        let Some(open) = &reading.open else {
            return Self::read(path, blob_oid, reading);
        };
        let mut status = reading.graph.status;
        for e in open {
            if is_member(e) {
                status.lose_edges(LockReason::MemberEdge);
            } else if e.name_has_entry {
                status.lose_edges(LockReason::Overrides);
            } else {
                status.lose_entries(LockReason::Dangling);
            }
        }
        Self::with_status(path, blob_oid, reading.graph, status)
    }

    fn with_status(path: String, blob_oid: String, graph: LockGraph, status: LockStatus) -> Self {
        LockOccurrence {
            path,
            blob_oid,
            format: graph.format,
            status,
            content: LockContent::Graph(Box::new(graph)),
            loose: Vec::new(),
            modules: Vec::new(),
        }
    }

    /// A lockfile that was not read in this snapshot. `why` as for
    /// [`LockDraft::stopped`].
    pub fn unread(path: String, blob_oid: String, format: LockFormat, why: LockReason) -> Self {
        let mut status = LockStatus::READ;
        status.lose_entries(whole(why));
        LockOccurrence {
            path,
            blob_oid,
            format,
            content: LockContent::NotRead,
            status,
            loose: Vec::new(),
            modules: Vec::new(),
        }
    }

    /// Take the content away again, because this snapshot has no room for
    /// it. Everything that points into the content goes too, and no module
    /// keeps a start or a state that says its starts are known.
    ///
    /// A manifest that was not read in full keeps saying so: that reason
    /// comes first. `why` as for [`LockDraft::stopped`].
    ///
    /// This cannot be undone, so a cached output that serves other
    /// snapshots is copied first.
    pub fn drop_content(&mut self, why: LockReason) {
        self.content = LockContent::NotRead;
        self.status.lose_entries(whole(why));
        self.loose = Vec::new();
        for m in &mut self.modules {
            m.starts = Vec::new();
            if m.state != StartsState::Partial(StartsReason::ManifestNotRead) {
                m.state = StartsState::LockfileNotRead;
            }
        }
    }

    /// Put what belongs to this occurrence in its stored form, without
    /// repeats: loose rows, modules and starts. Two aliases of one package,
    /// for example, give one start twice.
    ///
    /// Past [`LockCaps::loose`] the edges are not read, and without edges
    /// there is nothing to exchange.
    fn finish(&mut self, caps: &LockCaps) {
        self.loose.sort_unstable();
        self.loose.dedup();
        if self.loose.len() > caps.loose {
            self.status.lose_edges(LockReason::LooseCap);
        }
        if self.status.edges_state() == LockState::NotRead {
            self.loose = Vec::new();
        }
        self.modules.sort_by_key(|m| m.module);
        self.modules.dedup_by(|m, kept| {
            if m.module != kept.module {
                return false;
            }
            kept.state = kept.state.first(m.state);
            kept.starts.append(&mut m.starts);
            true
        });
        for m in &mut self.modules {
            if m.state.state() == LockState::NotRead {
                m.starts = Vec::new();
            }
            m.starts.sort_unstable();
            m.starts.dedup();
        }
    }

    /// Take in another occurrence of the same path. If the two do not hold
    /// the same content, neither is trusted.
    fn merge(&mut self, mut other: LockOccurrence) {
        self.status = self.status.worse(other.status);
        self.loose.append(&mut other.loose);
        self.modules.append(&mut other.modules);
        if self.content != other.content {
            self.drop_content(self.status.entries.unwrap_or(LockReason::ParseError));
        }
    }

    /// Move the module indices up by `base` ([`crate::ParseOutput::extend`]).
    /// Entry ordinals belong to the lockfile and stay.
    pub(crate) fn rebase(&mut self, base: u32) {
        for m in &mut self.modules {
            m.module = ModuleIdx(m.module.0.saturating_add(base));
        }
    }
}

/// The occurrences of one snapshot as [`finish_occurrences`] leaves them,
/// and the only form in which they may be inserted: whatever writes them
/// takes this type, so that forgetting the call does not compile. They can
/// be read and not changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishedLocks(Vec<LockOccurrence>);

impl FinishedLocks {
    /// In path order.
    pub fn as_slice(&self) -> &[LockOccurrence] {
        &self.0
    }
}

/// Put all occurrences of one snapshot in their stored form: each one
/// finished ([`LockOccurrence::finish`]), one per path, each module under
/// one, in path order.
///
/// The tables refuse a second row for the same key, and an error there would
/// stop the build of every repository because of one. Repeats that agree
/// become one row. Repeats that do not agree leave nothing that says read:
/// a path with two contents is not read, and a module under two lockfiles
/// stays under the first and is [`StartsReason::DeclarationNotCompared`].
///
/// Whatever takes content away ([`LockOccurrence::drop_content`]) comes
/// before this. The loose rows of the snapshot are capped here, in path
/// order: an occurrence that would pass [`LockCaps::snapshot_loose`] keeps
/// none and its edges are not read, and it uses up nothing.
pub fn finish_occurrences(mut locks: Vec<LockOccurrence>, caps: &LockCaps) -> FinishedLocks {
    locks.sort_by(|a, b| a.path.cmp(&b.path));
    let mut one_per_path: Vec<LockOccurrence> = Vec::with_capacity(locks.len());
    for l in locks.drain(..) {
        match one_per_path.last_mut() {
            Some(kept) if kept.path == l.path => kept.merge(l),
            _ => one_per_path.push(l),
        }
    }
    let mut locks = one_per_path;

    // Module -> where it is kept (occurrence, position in it).
    let mut kept_at: HashMap<ModuleIdx, (usize, usize)> = HashMap::new();
    let mut doubted: Vec<((usize, usize), StartsState)> = Vec::new();
    let mut loose = 0usize;
    for (i, l) in locks.iter_mut().enumerate() {
        l.finish(caps);
        if loose.saturating_add(l.loose.len()) > caps.snapshot_loose {
            l.status.lose_edges(LockReason::LooseCap);
            l.loose = Vec::new();
        }
        loose += l.loose.len();
        let mut n = 0;
        l.modules.retain(|m| match kept_at.entry(m.module) {
            Entry::Occupied(at) => {
                doubted.push((*at.get(), m.state));
                false
            }
            Entry::Vacant(at) => {
                at.insert((i, n));
                n += 1;
                true
            }
        });
    }
    for ((i, n), state) in doubted {
        if let Some(m) = locks.get_mut(i).and_then(|l| l.modules.get_mut(n)) {
            // "Not read" is about the lockfile that is dropped, not about
            // the one that is kept: of that only the choice is in doubt.
            let other = match state {
                StartsState::Partial(_) => state,
                StartsState::Read | StartsState::NoOwnEntry | StartsState::LockfileNotRead => {
                    StartsState::Partial(StartsReason::DeclarationNotCompared)
                }
            };
            m.state = m.state.first(other);
        }
    }
    FinishedLocks(locks)
}
