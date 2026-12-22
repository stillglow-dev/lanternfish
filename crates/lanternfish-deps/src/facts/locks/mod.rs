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
pub mod npm;
pub mod pnpm;
pub mod yarn;

#[cfg(test)]
mod tests;

use crate::model::{Ecosystem, ModuleIdx};

/// Version of the lock tables and of what fills them, stored as
/// `meta.bf_lock_version`. A graph without it, or with another value, has
/// no usable lock data, whatever tables it has
/// ([`super::store::has_lock_facts`]).
pub const LOCK_VERSION: &str = "1";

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
    /// The file is not UTF-8.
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
    pub const ALL: [LockReason; 20] = [
        LockReason::ExcludedByConfig,
        LockReason::SizeCap,
        LockReason::SnapshotBudget,
        LockReason::MissingBlob,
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
/// ([`LockOccurrence::status`]). The default is "both read".
///
/// Losses are only ever added. Whatever makes the entries incomplete also
/// makes the edges incomplete: a missing entry has missing edges.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct LockStatus {
    entries: Option<LockReason>,
    edges: Option<LockReason>,
}

/// The first of two reasons in order of precedence.
fn first(a: Option<LockReason>, b: Option<LockReason>) -> Option<LockReason> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

impl LockStatus {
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
    /// Bits of [`flag`]; `None` when the entry states nothing.
    ///
    /// A bit that is not set is only a statement where the format states
    /// that bit. npm states [`flag::DEV`] for every entry, so there `Some(0)`
    /// is "not a development dependency". Cargo and yarn never state it, so
    /// `Some(flag::REPLACED)` leaves the scope unknown, as `None` does.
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

/// What the bytes of one lockfile state, whoever has them. Two occurrences
/// of the same bytes and format must give equal graphs, so nothing here may
/// come from a path, a manifest or another file.
///
/// A reader fills it and passes it through [`LockGraph::finish`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockGraph {
    /// Which reader read it.
    pub format: LockFormat,
    /// The format version as the file states it.
    pub format_version: Option<String>,
    /// What is known, from the bytes alone.
    pub status: LockStatus,
    /// Entries or lines skipped.
    pub skipped: u64,
    /// Stated edges with no target in the file. For yarn classic, not those
    /// whose key is missing: the bytes cannot tell a missing package from
    /// one the file leaves out, so such an edge is an [`OpenEdge`] instead.
    pub dangling: u64,
    /// Installed instances, in file order.
    pub entries: Vec<LockEntry>,
    /// Edges between them; may contain cycles.
    pub edges: Vec<LockEdge>,
}

impl LockGraph {
    /// An empty graph that counts as read.
    pub fn new(format: LockFormat, format_version: Option<String>) -> Self {
        LockGraph {
            format,
            format_version,
            status: LockStatus::default(),
            skipped: 0,
            dangling: 0,
            entries: Vec::new(),
            edges: Vec::new(),
        }
    }

    /// Put the graph in its stored form: apply the caps, drop what the
    /// status says is not read, and sort the edges without repeats. A cap
    /// drops the whole layer: a list cut at the cap would depend on file
    /// order and look complete.
    ///
    /// This bounds what is stored, not the work of a reader, which has to
    /// stop by itself once it passes a cap.
    #[must_use]
    pub fn finish(mut self, caps: &LockCaps) -> Self {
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
            return self;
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
        self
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
///
/// A reader hands over **every** open edge. One that it drops cannot be
/// noticed later, and the lockfile would read as complete. They count
/// towards [`LockCaps::edges`] while reading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockReading {
    /// What the bytes state.
    pub graph: LockGraph,
    /// Edges the bytes cannot settle; empty except for yarn classic.
    pub open: Vec<OpenEdge>,
}

impl From<LockGraph> for LockReading {
    fn from(graph: LockGraph) -> Self {
        LockReading {
            graph,
            open: Vec::new(),
        }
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
    /// Manifest and lockfile disagree.
    StaleLockfile,
    /// A declaration states something that cannot be compared.
    DeclarationNotCompared,
}

impl StartsReason {
    /// Every reason, in order of precedence.
    pub const ALL: [StartsReason; 3] = [
        StartsReason::ManifestNotRead,
        StartsReason::StaleLockfile,
        StartsReason::DeclarationNotCompared,
    ];

    /// Stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            StartsReason::ManifestNotRead => "manifest_not_read",
            StartsReason::StaleLockfile => "stale_lockfile",
            StartsReason::DeclarationNotCompared => "declaration_not_compared",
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
    /// All of them, and the manifest agrees with the lockfile.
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
    /// [`LockOccurrence::judged`] never gets a lockfile that is read.
    pub fn read(path: String, blob_oid: String, reading: impl Into<LockReading>) -> Self {
        let LockReading { graph, open } = reading.into();
        let mut status = graph.status;
        if !open.is_empty() {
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
    pub fn judged(
        path: String,
        blob_oid: String,
        reading: LockReading,
        mut is_member: impl FnMut(&OpenEdge) -> bool,
    ) -> Self {
        let LockReading { graph, open } = reading;
        let mut status = graph.status;
        for e in &open {
            if is_member(e) {
                status.lose_edges(LockReason::MemberEdge);
            } else if e.name_has_entry {
                status.lose_edges(LockReason::Overrides);
            } else {
                status.lose_entries(LockReason::Dangling);
            }
        }
        Self::with_status(path, blob_oid, graph, status)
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

    /// A lockfile that was not read in this snapshot.
    pub fn unread(path: String, blob_oid: String, format: LockFormat, why: LockReason) -> Self {
        let mut status = LockStatus::default();
        status.lose_entries(why);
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
    /// comes first.
    pub fn drop_content(&mut self, why: LockReason) {
        self.content = LockContent::NotRead;
        self.status.lose_entries(why);
        self.loose = Vec::new();
        for m in &mut self.modules {
            m.starts = Vec::new();
            if m.state != StartsState::Partial(StartsReason::ManifestNotRead) {
                m.state = StartsState::LockfileNotRead;
            }
        }
    }

    /// Put the loose rows in their stored form: sorted, without repeats and
    /// under [`LockCaps::loose`]. Past the cap the edges are not read, and
    /// without edges there is nothing to exchange.
    pub fn finish_loose(&mut self, caps: &LockCaps) {
        self.loose.sort_unstable();
        self.loose.dedup();
        if self.loose.len() > caps.loose {
            self.status.lose_edges(LockReason::LooseCap);
        }
        if self.status.edges_state() == LockState::NotRead {
            self.loose = Vec::new();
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
