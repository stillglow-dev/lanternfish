//! Effective build facts (design `docs/design/build-facts.md`).
//!
//! A build fact is a statically derived, cited, possibly incomplete answer
//! to "which version of coordinate C does module M of repo@ref resolve, in
//! scope S (and condition K)". Nothing here runs a build tool or evaluates a
//! script: the resolvers ([`maven`], [`gradle`]) are pure functions over
//! parsed files and a corpus of publisher snapshots.
//!
//! The value of a fact is not stored as one winner. Each module keeps its
//! ordered list of value **sources** ([`Source`]: itself, its parents, its
//! imported BOMs, its platforms) and each fact keeps the **candidate** value
//! every source supplies ([`Candidate`]). [`select`] walks the sources for
//! one principal's visible set at query time (design §5.3), so a hidden
//! publisher reads exactly as an absent one, and an unknown source that
//! could manage the coordinate stops the walk instead of letting a lower
//! source answer for it.

pub mod agreement;
pub mod eco;
pub mod exposure;
pub mod gradle;
pub mod indirect;
pub mod maven;
pub mod pins;
pub mod sample;
pub mod serve;
pub mod store;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::model::{Ecosystem, Scope, SnapshotId};
use crate::version::Version;

/// Version of the resolution rules (design §5.1 `bf_resolver_version`). A
/// graph built under another version is rebuilt, never mixed. 2: the
/// lockfile ecosystems (design §13) and the `version.rs` fixes (pre-release
/// order, PEP 440 post releases, npm / Cargo partial bounds) that Maven and
/// Gradle facts also compare with. 3: an unexpanded `$(..)` / `${..}`
/// requirement is `unresolved(unevaluated_expression)` and a NuGet version
/// no grammar reads is `unresolved(unparsed_version)` (both were `range`).
/// 4: go.work makes a member's require a lower bound and replaces follow
/// cmd/go precedence; a Gradle prefer-only version is unresolved; a Gradle
/// lockfile needs enabled locking and a line for the fact's scope; Maven
/// management keys on type/classifier, a nearer BOM import discards a
/// farther one of the same BOM, module profile properties qualify the main
/// values, and parent dependencies are inherited facts; caps are budgeted
/// per enclosing publisher, every publisher of a source (up to
/// [`MAX_PUBLISHERS`]) is expanded and [`MAX_TIES`] applies to the visible
/// ones, and a candidate carries its own scope. 5 (agent-tools §5): a
/// Gradle `kotlin("x")` is a fact (`>=V`, or the `coreLibrariesVersion` /
/// Kotlin plugin default), and the Gradle and NuGet published-form rules
/// change which rows are `confirmed` / `differs`. 6: one BOM imported twice
/// counts as in Maven, by its key as it is written, and is `declared_twice`
/// where a parent in another repository or a profile decides which one stays.
/// 7: a dependency that a parent lists without a version is there only with
/// that parent. 8: a Gradle rule for a group shows what a platform lists only
/// with that platform. 9: what a parent lists without a version is kept once
/// for each publisher of that parent, and names the way to it also where the
/// version is not known. 10: a repository that names itself has no module of
/// another branch. That is in the dependency rows, not in the build facts, so
/// this is the version of both, and what serves a graph of another version
/// refuses it ([`crate::store::open_current`]). 11: a BOM that a parent's own
/// parent imports is there only with the publisher of both. 12: that too many
/// publish something is told of what the caller sees named. 13: what a
/// profile changes is there only with the parents that lead to its property.
/// 14: a cycle and a chain that is too long are told to who sees all of it.
/// 15: more ways through the publishers of parents are read, and where they
/// are cut is told. 16: the managed entries of one publisher have their own
/// room, whatever others have. 17: the candidates of one source stay
/// in the order in which they are written. 18: a dependency by URL comes from
/// every repository that has the URL (in the dependency rows, as 10). 19: how a
/// submodule's pin relates to a ref follows from this ref alone, and a ref that
/// cannot be read is marked itself (in the rows of the pins).
pub const RESOLVER_VERSION: &str = "19";

/// The note of a rule that applies to a name only because a platform lists
/// that name.
const LISTED: &str = "applies to a listed name";

/// Hops per candidate (design §8): longer chains are `chain_cap`.
pub const MAX_HOPS: usize = 64;
/// Visible publishers (ties) the selector considers per source (design
/// §8): more is `tie_cap`. Applied per principal, after visibility.
pub const MAX_TIES: usize = 16;
/// Publishers stored and expanded per source, hidden ones included. More
/// than this marks the source [`PUBLISHER_CAP`]: unknown for everyone.
pub const MAX_PUBLISHERS: usize = 64;
/// [`Source::notes`] marker: the source has more than [`MAX_PUBLISHERS`]
/// publishers; it answers `tie_cap` for every principal.
pub const PUBLISHER_CAP: &str = "publisher_cap";
/// [`Source::notes`] marker: a placeholder for content a cap kept the
/// resolver from reading; it answers `source_cap` as an unknown source.
pub const CAP_SENTINEL: &str = "cap_sentinel";
/// [`Source::notes`] marker: one BOM is imported twice in a POM, and it is not
/// known which one counts. The source stands for both, as an unknown source.
pub const TWICE: &str = "import_twice";
/// [`Fact::notes`] marker, with a `seq:tie`: the fact is there only with one of
/// the publishers that it names so, and what they are nested under.
const GIVEN_BY: &str = "given_by ";
/// Module reasons whose cause can lie in what parents and BOMs of other
/// repositories write. Each stands with the publisher that it is under
/// (`bom_cycle 3:1`, by `seq:tie`), if any, and is told to who sees that one and
/// all that it is nested under ([`Seen::told`]).
const WAY_REASONS: [&str; 4] = [
    "bom_cycle",
    "bom_depth_cap",
    "parent_cycle",
    "parent_depth_cap",
];
/// Ceiling on sources per module, all publishers together. Per-publisher
/// budgets ([`MAX_SOURCES`]) come first; this one is the memory bound and
/// is reported as `corpus_cap`.
pub const MAX_SOURCES_TOTAL: usize = 2048;
/// Publisher choices the selector explores per fact before it gives up
/// with `tie_cap` (the bounded stand-in for the query-time recompute).
pub const MAX_WORLDS: usize = 64;
/// Ways through the publishers of parents that one module reads above
/// [`MAX_WORLDS`] of a chain. How many of them an answer takes is counted at the
/// question. More are a `corpus_cap`.
pub const MAX_WAYS: usize = 1024;
/// The entries of the POMs on those ways, all together. More are a `corpus_cap`.
pub const MAX_WAY_ENTRIES: usize = 200_000;
/// Sources allocated per budget owner (design §8): the module's own
/// content, or the subtree read from one cross-repo publisher. A hidden
/// publisher's subtree can thus never use up a visible one's budget.
pub const MAX_SOURCES: usize = 256;

/// How sure a value is (design §1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValueKind {
    /// The single version the build selects.
    Exact,
    /// A set the build selects within (a Gradle lower bound, a Maven range).
    Range,
    /// Not statically determinable; the reason says why.
    Unresolved,
}

impl ValueKind {
    /// Stable name.
    pub fn as_str(self) -> &'static str {
        match self {
            ValueKind::Exact => "exact",
            ValueKind::Range => "range",
            ValueKind::Unresolved => "unresolved",
        }
    }
}

/// Which value of a fact (design §1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Slot {
    /// What the repo's own build selects (a lockfile beats a declaration).
    Build,
    /// What the declarations alone resolve to.
    Declared,
    /// What a published artifact states to its consumers.
    Consumer,
}

impl Slot {
    /// Stable name.
    pub fn as_str(self) -> &'static str {
        match self {
            Slot::Build => "build",
            Slot::Declared => "declared",
            Slot::Consumer => "consumer",
        }
    }
}

/// Why a module has a fact for a coordinate (design §1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// The module declares the coordinate.
    Direct,
    /// Management (dependencyManagement, a platform, constraints) pins it
    /// whenever it is in the graph, transitively included.
    Managed,
    /// A transitive lockfile entry.
    LockOnly,
    /// A requirement that does not add the coordinate.
    Constraint,
}

impl Role {
    /// Stable name.
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Direct => "direct",
            Role::Managed => "managed",
            Role::LockOnly => "lock_only",
            Role::Constraint => "constraint",
        }
    }
}

/// How `build` and `declared` relate (design §1 `check`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckKind {
    /// No lockfile is involved, or the lock equals the declaration.
    Agree,
    /// The locked version satisfies a declared range.
    LockWithinRange,
    /// The locked version does not satisfy the declaration (stale lock,
    /// override, or a resolver bug).
    LockOutsideDeclared,
    /// A transitive lock entry with no declaration.
    LockOnly,
    /// No lockfile covers the key in an ecosystem that has one.
    NoLock,
    /// A lockfile exists but was not parsed.
    LockUnparsed,
    /// A parsed lockfile covers the module but has no entry for the key
    /// (an optional or peer dependency not installed, a feature not
    /// enabled, or a join miss); `build` falls back to the declaration.
    LockMissing,
    /// A lock entry was found but the declaration could not be compared
    /// with it (a spec the range model does not read). Never counted as
    /// agreement.
    LockUnchecked,
}

impl CheckKind {
    /// Stable name.
    pub fn as_str(self) -> &'static str {
        match self {
            CheckKind::Agree => "agree",
            CheckKind::LockWithinRange => "lock_within_range",
            CheckKind::LockOutsideDeclared => "lock_outside_declared",
            CheckKind::LockOnly => "lock_only",
            CheckKind::NoLock => "no_lock",
            CheckKind::LockUnparsed => "lock_unparsed",
            CheckKind::LockMissing => "lock_missing",
            CheckKind::LockUnchecked => "lock_unchecked",
        }
    }
}

/// What kind of value source a [`Source`] is (design §5.1 `bf_source.kind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    /// The module's own build file.
    SelfModule,
    /// A lockfile.
    Lockfile,
    /// A Maven parent POM.
    Parent,
    /// An imported Maven BOM (`<scope>import</scope>`).
    Bom,
    /// A Gradle `platform(...)`.
    Platform,
    /// A Gradle `enforcedPlatform(...)`.
    EnforcedPlatform,
    /// A Gradle version catalog.
    Catalog,
}

impl SourceKind {
    /// Stable name.
    pub fn as_str(self) -> &'static str {
        match self {
            SourceKind::SelfModule => "self",
            SourceKind::Lockfile => "lockfile",
            SourceKind::Parent => "parent",
            SourceKind::Bom => "bom",
            SourceKind::Platform => "platform",
            SourceKind::EnforcedPlatform => "enforced_platform",
            SourceKind::Catalog => "catalog",
        }
    }

    /// The reason a source of this kind gives when its content is unknown.
    fn unknown_reason(self) -> &'static str {
        match self {
            SourceKind::Parent => "external_parent",
            SourceKind::Bom => "external_bom",
            SourceKind::Platform | SourceKind::EnforcedPlatform => "external_platform",
            SourceKind::SelfModule | SourceKind::Lockfile | SourceKind::Catalog => "unknown_source",
        }
    }
}

/// A location in some repo@ref, as cited (`repo@ref:path#Lline`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Cite {
    /// Manifest `repo_id`.
    pub repo_id: String,
    /// Full ref name.
    pub ref_name: String,
    /// Repo-relative path.
    pub path: String,
    /// 1-based line, when the fact has one.
    pub line: Option<u32>,
    /// Blob id of the file.
    pub blob_oid: String,
}

impl Cite {
    /// A cite of `path#line` in `snapshot`.
    pub fn new(snapshot: &SnapshotId, path: &str, line: Option<u32>, blob_oid: &str) -> Cite {
        Cite {
            repo_id: snapshot.repo_id.clone(),
            ref_name: snapshot.ref_name.clone(),
            path: path.to_string(),
            line,
            blob_oid: blob_oid.to_string(),
        }
    }

    /// `repo@ref:path#Lline` (branch prefix dropped, as `Provenance::cite`).
    pub fn render(&self) -> String {
        let r = self
            .ref_name
            .strip_prefix("refs/heads/")
            .unwrap_or(&self.ref_name);
        match self.line {
            Some(l) => format!("{}@{}:{}#L{}", self.repo_id, r, self.path, l),
            None => format!("{}@{}:{}", self.repo_id, r, self.path),
        }
    }
}

/// One step of a value's provenance chain (design §1).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Hop {
    /// `declares`, `property`, `parent`, `bom_import`, `managed_entry`,
    /// `catalog`, `platform`, `constraint`, `force`, `strictly`, `lock`, ...
    pub role: String,
    /// Where.
    pub at: Cite,
    /// Free-form detail (the property name, the import path, ...).
    pub note: Option<String>,
}

impl Hop {
    /// A hop with no note.
    pub fn new(role: &str, at: Cite) -> Hop {
        Hop {
            role: role.to_string(),
            at,
            note: None,
        }
    }

    /// A hop with a note.
    pub fn noted(role: &str, at: Cite, note: impl Into<String>) -> Hop {
        Hop {
            role: role.to_string(),
            at,
            note: Some(note.into()),
        }
    }
}

/// A snapshot that publishes a cross-repo source at exactly the requested
/// version (design §2 no-fallback rule).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Publisher {
    /// The publishing snapshot's repo.
    pub repo_id: String,
    /// The publishing snapshot's ref.
    pub ref_name: String,
    /// The publication's file and line.
    pub at: Cite,
    /// Notes the selector repeats when this publisher is the one in use
    /// (`profiles_ignored g:a:V`, ...). Per publisher, so a hidden one's
    /// notes never show.
    pub notes: Vec<String>,
}

/// A value source of one module, in precedence order (design §5.1
/// `bf_source`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    /// Precedence: 0 first. Unique per module.
    pub seq: u32,
    /// What it is.
    pub kind: SourceKind,
    /// An unknown source of this kind stops the walk (Maven parent / BOM,
    /// Gradle enforced platform). A non-blocking one (a Gradle platform)
    /// only adds a note.
    pub blocking: bool,
    /// `false` for a cross-repo source, whose content is only known through
    /// [`Source::publishers`]. A local source (the module itself, a parent
    /// in the same snapshot, a lockfile) is always known.
    pub local: bool,
    /// Requested `group:artifact` of a cross-repo source.
    pub ga: Option<String>,
    /// Requested version of a cross-repo source.
    pub version: Option<String>,
    /// The line, in the *consumer's* own file (or in the source that
    /// imports it), that names this source. Naming the requested GA:V leaks
    /// nothing: the consumer states it.
    pub cite: Cite,
    /// Alternative publishers (tie `i + 1` is `publishers[i]`), sorted by
    /// `(repo_id, ref_name)`. Empty: no snapshot publishes it at the exact
    /// version. Unused when `local`.
    pub publishers: Vec<Publisher>,
    /// A source nested under a cross-repo source (a BOM's parent or nested
    /// import) applies only when that `(seq, tie)` publisher is the one in
    /// use.
    pub under: Option<(u32, u32)>,
    /// Detail the selector repeats as a note when it walks past the source
    /// (`profiles_ignored`, ...).
    pub notes: Vec<String>,
}

/// Whether `note` is for the selector and is not to be shown.
pub(crate) fn is_marker(note: &str) -> bool {
    [CAP_SENTINEL, PUBLISHER_CAP, TWICE].contains(&note) || note.starts_with(GIVEN_BY)
}

/// The publishers that [`GIVEN_BY`] markers name.
fn givers(notes: &[String]) -> impl Iterator<Item = (u32, u32)> + '_ {
    notes.iter().filter_map(|n| {
        let (seq, tie) = n.strip_prefix(GIVEN_BY)?.split_once(':')?;
        Some((seq.parse().ok()?, tie.parse().ok()?))
    })
}

/// The [`GIVEN_BY`] markers of a fact with these ways to it, each by its
/// innermost publisher. None when one is there for everybody.
fn given_by(ways: impl IntoIterator<Item = Option<(u32, u32)>>) -> Vec<String> {
    let ways: Option<BTreeSet<(u32, u32)>> = ways.into_iter().collect();
    let of = |(seq, tie): (u32, u32)| format!("{GIVEN_BY}{seq}:{tie}");
    ways.into_iter().flatten().map(of).collect()
}

impl Source {
    /// Whether it has more than [`MAX_PUBLISHERS`] publishers.
    fn is_capped(&self) -> bool {
        self.notes.iter().any(|n| n == PUBLISHER_CAP)
    }

    /// `external_bom g:a:V` / `external_parent g:a:V` / ...
    pub fn unknown_reason(&self) -> String {
        let mut s = if self.notes.iter().any(|n| n == CAP_SENTINEL) {
            "source_cap".to_string()
        } else if self.notes.iter().any(|n| n == PUBLISHER_CAP) {
            "tie_cap".to_string()
        } else if self.notes.iter().any(|n| n == TWICE) {
            "declared_twice".to_string()
        } else {
            self.kind.unknown_reason().to_string()
        };
        if let Some(ga) = &self.ga {
            s.push(' ');
            s.push_str(ga);
            if let Some(v) = &self.version {
                s.push(':');
                s.push_str(v);
            }
        }
        s
    }

    fn hop_role(&self) -> &'static str {
        match self.kind {
            SourceKind::Parent => "parent",
            SourceKind::Bom => "bom_import",
            SourceKind::Platform | SourceKind::EnforcedPlatform => "platform",
            SourceKind::Lockfile => "lock",
            SourceKind::Catalog => "catalog",
            SourceKind::SelfModule => "declares",
        }
    }

    /// The candidate a source with no known content yields: what the
    /// resolver stores when it is absent and what [`select`] answers when it
    /// is hidden, byte for byte.
    pub fn unknown_candidate(&self, slot: Slot, rank: u32) -> Candidate {
        Candidate {
            slot,
            rank,
            tie: 0,
            value: None,
            kind: ValueKind::Unresolved,
            source: self.kind.as_str().to_string(),
            reason: Some(self.unknown_reason()),
            hops: vec![Hop::new(self.hop_role(), self.cite.clone())],
            needs: Vec::new(),
            scope: None,
            over: None,
        }
    }
}

/// One value a source supplies for a fact (design §5.1 `bf_candidate`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    /// Which value of the fact.
    pub slot: Slot,
    /// The supplying source's [`Source::seq`].
    pub rank: u32,
    /// The supplying publisher (0 for a local source).
    pub tie: u32,
    /// The value, `None` when unresolved.
    pub value: Option<String>,
    /// How sure.
    pub kind: ValueKind,
    /// `declared`, `managed`, `bom`, `parent`, `catalog`, `platform`,
    /// `constraint`, `force`, `strictly`, `lockfile`, ...
    pub source: String,
    /// Mandatory with [`ValueKind::Unresolved`].
    pub reason: Option<String>,
    /// The cited chain, declaring line first.
    pub hops: Vec<Hop>,
    /// Further cross-repo publishers `(seq, tie)` the value was computed
    /// from (a property found in, or looked for in, a corpus parent). The
    /// candidate applies only when every one of them is the publisher in
    /// use.
    pub needs: Vec<(u32, u32)>,
    /// The scope the supplying entry gives (a Maven managed entry's
    /// `<scope>`), when it can differ from candidate to candidate: the
    /// caller sees the selected candidate's, never a hidden one's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<Scope>,
    /// For what a profile gives: the publishers `(seq, tie)` that lead to its
    /// property. For who does not see one of them the candidate is not there.
    /// For who sees them it replaces what the same POM gives without a
    /// profile, where that needs all of them too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub over: Option<Vec<(u32, u32)>>,
}

/// How a fact's candidates combine (design §2: `kind` encodes the
/// ecosystem's selection rule).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Combine {
    /// The first source that supplies a value wins (Maven, CPM, ...).
    First,
    /// `exact` candidates win in source order; otherwise the result is the
    /// highest of every `range` lower bound (`>=v`) walked (Gradle conflict
    /// resolution without lock, force, strictly or enforced platform).
    MaxLowerBound,
}

/// A build fact (design §1, §5.1 `bf_fact`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fact {
    /// Ecosystem of the coordinate.
    pub ecosystem: Ecosystem,
    /// Normalized coordinate name (`group:artifact`).
    pub name: String,
    /// Scope.
    pub scope: Scope,
    /// Static qualifier (`profile:<id>`, Gradle configuration, ...).
    pub condition: Option<String>,
    /// Why the module has the fact.
    pub role: Role,
    /// How `build` and `declared` relate.
    pub check: CheckKind,
    /// Combination rule.
    pub combine: Combine,
    /// The declaring line in the module's own file, for a direct fact.
    pub declared_at: Option<Cite>,
    /// Every candidate, every slot.
    pub candidates: Vec<Candidate>,
    /// Notes on the fact (`conditional`, `reject 1.3`, ...).
    pub notes: Vec<String>,
}

/// Every fact of one module (design §5.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleFacts {
    /// The module's snapshot.
    pub snapshot: SnapshotId,
    /// The module's manifest (`pom.xml`, `build.gradle.kts`); joins to the
    /// graph's `module.manifest_path`.
    pub manifest_path: String,
    /// Sources in precedence order.
    pub sources: Vec<Source>,
    /// Facts.
    pub facts: Vec<Fact>,
    /// Coordinate-independent reasons (`computed_config`, `managed_cap`,
    /// ...): every fact of the module is qualified by them.
    pub reasons: Vec<String>,
    /// Every `(repo, ref, path, blob_oid)` the resolver read, own snapshot
    /// and corpus, for the incremental digest (design §5.4). It names every
    /// publisher, hidden ones included: it feeds the digest and cross-repo
    /// invalidation only, never any output (as do the publisher rows of
    /// [`Source::publishers`], which reach output only through [`select`]).
    pub inputs: Vec<(String, String, String, String)>,
}

impl ModuleFacts {
    /// BLAKE3-free stable digest key: the sorted input list, rendered. The
    /// store hashes it (design §5.4 `input_digest`).
    pub fn input_key(&self) -> String {
        let mut v: Vec<String> = self
            .inputs
            .iter()
            .map(|(r, f, p, b)| format!("{r}@{f}:{p}={b}"))
            .collect();
        v.sort();
        v.dedup();
        let mut s = format!("bf{RESOLVER_VERSION}\n");
        for x in v {
            s.push_str(&x);
            s.push('\n');
        }
        s
    }
}

/// What a principal sees of one fact slot (design §5.3). Never carries a
/// rank or tie number: those depend on which publishers exist, so they
/// would tell a hidden corpus from an absent one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Selection {
    /// The value, `None` when unresolved.
    pub value: Option<String>,
    /// How sure.
    pub kind: ValueKind,
    /// The supplying source's label.
    pub source: String,
    /// Why, when unresolved.
    pub reason: Option<String>,
    /// The cited chain of the selected candidate.
    pub hops: Vec<Hop>,
    /// Other visible publishers that agree (rendered cites, sorted).
    pub also: Vec<String>,
    /// Notes collected on the walk (`unknown_platform g:a:V`, ...), sorted.
    pub notes: Vec<String>,
    /// The selected candidate's own scope, when it carries one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<Scope>,
}

/// One walk's end.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    /// A candidate, or an aggregated lower bound.
    Value(Candidate, Vec<String>),
    /// Nothing supplied a value.
    End(Vec<String>),
}

struct Walk<'a> {
    sources: &'a [Source],
    cands: Vec<&'a Candidate>,
    combine: Combine,
    /// Eligible ties per source index (empty for an unknown cross-repo
    /// source; `[0]` for a local one).
    elig: Vec<Vec<u32>>,
    by_seq: std::collections::HashMap<u32, usize>,
    worlds: usize,
    capped: bool,
}

impl<'a> Walk<'a> {
    fn idx(&self, seq: u32) -> Option<usize> {
        self.by_seq.get(&seq).copied()
    }

    /// Whether a source applies under the publisher choices in `world`: a
    /// nested source applies only under the publisher it was read from.
    fn active(&self, i: usize, world: &[Option<u32>]) -> bool {
        let mut cur = self.sources.get(i).and_then(|s| s.under);
        let mut guard = 0;
        while let Some((pseq, ptie)) = cur {
            guard += 1;
            if guard > MAX_SOURCES {
                return false;
            }
            let Some(pi) = self.idx(pseq) else {
                return false;
            };
            if world.get(pi).copied().flatten() != Some(ptie) {
                return false;
            }
            cur = self.sources.get(pi).and_then(|s| s.under);
        }
        true
    }

    fn walk(
        &mut self,
        start: usize,
        world: &mut Vec<Option<u32>>,
        mut notes: Vec<String>,
        mut lower: Vec<&'a Candidate>,
    ) -> Vec<Outcome> {
        let mut i = start;
        while i < self.sources.len() {
            let Some(s) = self.sources.get(i) else {
                break;
            };
            if !self.active(i, world) {
                i += 1;
                continue;
            }
            let tie = if s.local {
                0
            } else {
                let el = self.elig.get(i).cloned().unwrap_or_default();
                match world.get(i).copied().flatten() {
                    Some(t) => t,
                    None if el.is_empty() => {
                        if s.blocking {
                            let unknown = s.unknown_candidate(Slot::Build, s.seq);
                            return vec![Outcome::Value(unknown, notes)];
                        }
                        notes.push(format!(
                            "unknown_{}",
                            s.unknown_reason().trim_start_matches("external_")
                        ));
                        i += 1;
                        continue;
                    }
                    None if el.len() == 1 => {
                        let t = el.first().copied().unwrap_or(1);
                        if let Some(w) = world.get_mut(i) {
                            *w = Some(t);
                        }
                        t
                    }
                    None => return self.branch(i, i, &el, world, notes, lower),
                }
            };
            // Before the candidates: these notes are there whatever one needs.
            // A walk that comes back here adds them again, and they are told
            // once.
            for n in &s.notes {
                if !is_marker(n) {
                    notes.push(n.clone());
                }
            }
            if let Some(p) = (tie as usize)
                .checked_sub(1)
                .and_then(|k| s.publishers.get(k))
            {
                notes.extend(p.notes.iter().cloned());
            }
            let here: Vec<&'a Candidate> = self
                .cands
                .iter()
                .copied()
                .filter(|c| c.rank == s.seq && c.tie == tie)
                .collect();
            // One that needs a source of which no publisher is eligible is in
            // its place as it is when that source is absent.
            let mut applicable: Vec<Cow<'a, Candidate>> = Vec::new();
            for c in here {
                let mut ok = true;
                let mut open: Option<Candidate> = None;
                for &(nseq, ntie) in &c.needs {
                    let Some(ni) = self.idx(nseq) else {
                        ok = false;
                        break;
                    };
                    // What is nested under the unknown source is not there.
                    if open.is_some() && !self.active(ni, world) {
                        continue;
                    }
                    let nel = self.elig.get(ni).cloned().unwrap_or_default();
                    if nel.is_empty() {
                        // Computed from a source that is not known, here for
                        // its many publishers. The first one is named.
                        let Some(ns) = self.sources.get(ni) else {
                            ok = false;
                            break;
                        };
                        open.get_or_insert_with(|| unknown_of(c, ns));
                        continue;
                    }
                    match world.get(ni).copied().flatten() {
                        Some(t) if t == ntie => {}
                        Some(_) => {
                            ok = false;
                            break;
                        }
                        None if nel.len() == 1 => {
                            if nel.first() == Some(&ntie) {
                                if let Some(w) = world.get_mut(ni) {
                                    *w = Some(ntie);
                                }
                            } else {
                                ok = false;
                                break;
                            }
                        }
                        None => return self.branch(i, ni, &nel, world, notes, lower),
                    }
                }
                match open {
                    Some(open) if ok => applicable.push(Cow::Owned(open)),
                    None if ok => applicable.push(Cow::Borrowed(c)),
                    _ => {}
                }
            }
            if !applicable.is_empty() {
                // By the values that are told, never by one that is not.
                applicable.sort_by(|a, b| a.value.cmp(&b.value));
                let lowering = self.combine == Combine::MaxLowerBound;
                let range = |c: &Candidate| lowering && c.kind == ValueKind::Range;
                let decisive: Vec<&Candidate> = applicable
                    .iter()
                    .map(|c| &**c)
                    .filter(|c| !range(c))
                    .collect();
                // One that is not known is no range.
                lower.extend(applicable.iter().filter_map(|c| match c {
                    Cow::Borrowed(c) if range(c) => Some(*c),
                    _ => None,
                }));
                if let Some(&c) = decisive.first() {
                    let same = decisive
                        .iter()
                        .all(|o| o.value == c.value && o.kind == c.kind && o.reason == c.reason);
                    if !same {
                        let mut amb = c.clone();
                        amb.value = None;
                        amb.kind = ValueKind::Unresolved;
                        amb.reason = Some("ambiguous_source".into());
                        return vec![Outcome::Value(amb, notes)];
                    }
                    return vec![Outcome::Value(c.clone(), notes)];
                }
            }
            i += 1;
        }
        if lower.is_empty() {
            vec![Outcome::End(notes)]
        } else {
            vec![Outcome::Value(max_lower_bound(&lower), notes)]
        }
    }

    /// Explore each eligible publisher of source `bi`, resuming at `from`.
    fn branch(
        &mut self,
        from: usize,
        bi: usize,
        el: &[u32],
        world: &mut Vec<Option<u32>>,
        notes: Vec<String>,
        lower: Vec<&'a Candidate>,
    ) -> Vec<Outcome> {
        let mut out = Vec::new();
        for &t in el {
            if self.worlds >= MAX_WORLDS {
                self.capped = true;
                break;
            }
            self.worlds += 1;
            let saved = world.clone();
            if let Some(w) = world.get_mut(bi) {
                *w = Some(t);
            }
            out.extend(self.walk(from, world, notes.clone(), lower.clone()));
            *world = saved;
        }
        out
    }
}

/// `c` as it is without the publishers that are not seen. None: it is not there,
/// as another publisher of something it needs is seen. `at`: a source and its
/// publishers that are seen.
fn as_told<'c, 's>(
    c: &'c Candidate,
    at: &dyn Fn(u32) -> Option<(&'s Source, &'s [u32])>,
) -> Option<Cow<'c, Candidate>> {
    let mut unknown: Option<&Source> = None;
    let mut needs = Vec::new();
    for &(seq, tie) in &c.needs {
        let (s, seen) = at(seq)?;
        // What is nested under the unknown source is not there.
        if unknown.is_some() && !on_a_seen_way(at, s.under) {
            continue;
        }
        if seen.is_empty() {
            unknown.get_or_insert(s);
        } else if seen.contains(&tie) {
            needs.push((seq, tie));
        } else {
            return None;
        }
    }
    let Some(s) = unknown else {
        return Some(Cow::Borrowed(c));
    };
    Some(Cow::Owned(Candidate {
        needs,
        ..unknown_of(c, s)
    }))
}

/// What `c` is where `s`, which it needs, is not known: as the resolver has it
/// when that source is absent. What the entry says itself, and the way to who
/// lists it, do not hang on that source.
fn unknown_of(c: &Candidate, s: &Source) -> Candidate {
    let mut unknown = s.unknown_candidate(c.slot, c.rank);
    unknown.tie = c.tie;
    unknown.scope = c.scope;
    unknown.over.clone_from(&c.over);
    unknown.hops.splice(0..0, listed_by(c).iter().cloned());
    unknown
}

/// The candidates by slot and source, each once. Those of one source stay in
/// the order given, which has to be that in which they are written: an order by
/// their values, or by the parents that lead to them, would tell of what a
/// caller does not see.
fn in_order(cands: &mut Vec<Candidate>) {
    let mut all: Vec<(usize, Candidate)> = std::mem::take(cands).into_iter().enumerate().collect();
    // Equal ones next to each other, the first of them first.
    all.sort_by(|(_, a), (_, b)| {
        (a.slot, a.rank, a.tie, &a.value, &a.needs)
            .cmp(&(b.slot, b.rank, b.tie, &b.value, &b.needs))
    });
    all.dedup_by(|b, a| a.1 == b.1);
    all.sort_by_key(|(at, c)| (c.slot, c.rank, c.tie, *at));
    cands.extend(all.into_iter().map(|(_, c)| c));
}

/// `>=max` over range candidates whose value is `>=v` (or a bare version);
/// incomparable bounds are listed, sorted.
fn max_lower_bound(cs: &[&Candidate]) -> Candidate {
    let mut best: Option<(&Candidate, Version)> = None;
    let mut incomparable: BTreeSet<String> = BTreeSet::new();
    let mut hops: Vec<Hop> = Vec::new();
    for c in cs {
        hops.extend(c.hops.iter().cloned());
        let raw = c.value.as_deref().unwrap_or("");
        let bare = raw.trim_start_matches(">=").trim();
        match Version::parse(bare) {
            Some(v) => {
                let better = best.as_ref().is_none_or(|(_, b)| v > *b);
                if better {
                    best = Some((c, v));
                }
            }
            None => {
                incomparable.insert(bare.to_string());
            }
        }
    }
    hops.sort();
    hops.dedup();
    hops.truncate(MAX_HOPS);
    let base = best
        .as_ref()
        .map(|(c, _)| (*c).clone())
        .or_else(|| cs.first().map(|c| (*c).clone()));
    let Some(mut out) = base else {
        return Candidate {
            slot: Slot::Build,
            rank: 0,
            tie: 0,
            value: None,
            kind: ValueKind::Unresolved,
            source: "none".into(),
            reason: Some("no_version".into()),
            hops,
            needs: Vec::new(),
            scope: None,
            over: None,
        };
    };
    let mut parts: Vec<String> = Vec::new();
    if let Some((c, _)) = &best {
        parts.push(format!(
            ">={}",
            c.value
                .as_deref()
                .unwrap_or("")
                .trim_start_matches(">=")
                .trim()
        ));
    }
    for x in incomparable {
        parts.push(format!(">={x}"));
    }
    out.value = Some(parts.join(", "));
    out.kind = ValueKind::Range;
    if cs.iter().any(|c| c.source != out.source) {
        out.source = "requirements".into();
    }
    out.hops = hops;
    out
}

/// The way to the parent that lists what `c` gives a version from elsewhere,
/// with the line that lists it. Empty where the line has a version itself: then
/// that line is the source.
fn listed_by(c: &Candidate) -> &[Hop] {
    let to = c.hops.iter().rposition(|h| h.role == "inherited");
    match to.filter(|_| c.source != "inherited") {
        Some(n) => c.hops.get(..=n).unwrap_or_default(),
        None => &[],
    }
}

fn to_selection(c: &Candidate, notes: Vec<String>) -> Selection {
    Selection {
        value: c.value.clone(),
        kind: c.kind,
        source: c.source.clone(),
        reason: c.reason.clone(),
        hops: c.hops.clone(),
        also: Vec::new(),
        notes,
        scope: c.scope,
    }
}

fn norm_notes(mut n: Vec<String>) -> Vec<String> {
    n.sort();
    n.dedup();
    n
}

/// Select one slot of `fact` for a principal who sees the snapshots for
/// which `visible(repo_id, ref_name)` holds (design §5.3).
///
/// `None` means the fact does not exist for this principal: every candidate
/// of the slot comes from a publisher it cannot see, exactly as when those
/// publishers are absent from the corpus.
///
/// The answer is a pure function of the visible publishers and the
/// consumer's own lines: tie and rank numbers never reach it, and among
/// agreeing publishers the one cited first is the least `(repo, ref)`.
pub fn select(
    sources: &[Source],
    fact: &Fact,
    slot: Slot,
    visible: &dyn Fn(&str, &str) -> bool,
) -> Option<Selection> {
    select_if(sources, fact, slot, fact.declared_at.is_some(), visible)
}

/// As [`select`], for a slot that not every fact has: `None` also for a
/// declared fact when nothing the caller sees gives it that slot.
pub fn select_given(
    sources: &[Source],
    fact: &Fact,
    slot: Slot,
    visible: &dyn Fn(&str, &str) -> bool,
) -> Option<Selection> {
    select_if(sources, fact, slot, false, visible)
}

/// Whether the caller sees the publisher `from` and all that it is nested
/// under. `at` gives a source with its visible ties.
fn on_a_seen_way<'a>(
    at: &dyn Fn(u32) -> Option<(&'a Source, &'a [u32])>,
    from: Option<(u32, u32)>,
) -> bool {
    let mut cur = from;
    let mut guard = 0;
    while let Some((seq, tie)) = cur {
        guard += 1;
        let Some((s, seen)) = at(seq).filter(|_| guard <= MAX_SOURCES) else {
            return false;
        };
        if !seen.contains(&tie) {
            return false;
        }
        cur = s.under;
    }
    true
}

/// The sources of a module with the publishers that a caller sees.
pub(crate) struct Seen<'a>(std::collections::HashMap<u32, (&'a Source, Vec<u32>)>);

impl<'a> Seen<'a> {
    pub(crate) fn new(sources: &'a [Source], visible: &dyn Fn(&str, &str) -> bool) -> Self {
        let of = |s: &'a Source| {
            let all = s.publishers.iter().zip(1u32..);
            let ties = all.filter(|(p, _)| visible(&p.repo_id, &p.ref_name));
            let ties = match s.local {
                true => vec![0],
                false => ties.map(|(_, t)| t).collect(),
            };
            (s.seq, (s, ties))
        };
        Seen(sources.iter().map(of).collect())
    }

    fn way(&self, from: Option<(u32, u32)>) -> bool {
        let at = |seq: u32| self.0.get(&seq).map(|(s, ties)| (*s, ties.as_slice()));
        on_a_seen_way(&at, from)
    }

    /// The module reason `reason` as it is told, if it is: that something has
    /// more publishers than are read (`tie_cap g:a:v`) only where the module
    /// itself names it, or a publisher that the caller sees, with all on the way
    /// to it; and so those of [`WAY_REASONS`].
    pub(crate) fn told(&self, reason: String) -> Option<String> {
        if reason.starts_with("tie_cap ") {
            let mut capped = self.0.values().map(|(s, _)| s).filter(|s| s.is_capped());
            let named = capped.any(|s| s.unknown_reason() == reason && self.way(s.under));
            return named.then_some(reason);
        }
        let Some((name, at)) = reason.split_once(' ') else {
            return Some(reason);
        };
        if !WAY_REASONS.contains(&name) {
            return Some(reason);
        }
        let (seq, tie) = at.split_once(':')?;
        let from = (seq.parse().ok()?, tie.parse().ok()?);
        self.way(Some(from)).then(|| name.to_string())
    }
}

/// The candidates that need one publisher of a parent, for each of them that
/// the caller sees.
type Alike<'a> = Vec<Vec<&'a Candidate>>;

/// A parent with more visible publishers than are told apart ([`MAX_TIES`]) all
/// of which list the fact, and give it the same answer from a source before
/// that parent: its index, and the candidates by publisher, in the same order.
/// `cut`: the sources of which not all publishers are stored.
fn alike<'a>(
    sources: &[Source],
    seen: &[Vec<u32>],
    cut: &[bool],
    cands: &[&'a Candidate],
) -> Option<(usize, Alike<'a>)> {
    let at = |seq: u32| sources.iter().position(|s| s.seq == seq);
    // Another publisher on the way, by its place: its number is not the same
    // under each publisher of the parent.
    let place = |(seq, tie): (u32, u32)| {
        let s = sources.get(at(seq)?)?;
        let p = s.publishers.get((tie as usize).checked_sub(1)?)?;
        Some((&s.ga, &s.version, &p.repo_id, &p.ref_name))
    };
    let many = sources.iter().zip(seen).enumerate();
    let mut many =
        many.filter(|(i, (s, el))| !s.local && el.len() > MAX_TIES && cut.get(*i) == Some(&false));
    many.find_map(|(i, (s, el))| {
        let mut of: BTreeMap<u32, Vec<&'a Candidate>> = BTreeMap::new();
        for c in cands {
            for (_, tie) in c.needs.iter().filter(|(seq, _)| *seq == s.seq) {
                of.entry(*tie).or_default().push(*c);
            }
        }
        for c in of.values_mut() {
            c.sort_by(|a, b| a.value.cmp(&b.value));
        }
        let of: Option<Alike<'a>> = el.iter().map(|t| of.remove(t)).collect();
        let of = of?;
        let first = of.first()?;
        let same = |a: &Candidate, b: &Candidate| {
            let others = |c: &Candidate| -> Option<Vec<_>> {
                let more = c.needs.iter().filter(|(seq, _)| *seq != s.seq);
                more.map(|n| place(*n)).collect()
            };
            (
                a.rank, a.tie, &a.value, a.kind, &a.source, &a.reason, a.scope,
            ) == (
                b.rank, b.tie, &b.value, b.kind, &b.source, &b.reason, b.scope,
            ) && others(a).is_some_and(|x| Some(x) == others(b))
        };
        let listed = |c: &Candidate| c.hops.iter().any(|h| h.role == "inherited");
        let near = |c: &Candidate| at(c.rank).is_some_and(|r| r < i);
        let all = of.iter().all(|other| {
            other.len() == first.len() && other.iter().zip(first).all(|(a, b)| same(a, b))
        });
        (all && first.iter().all(|c| listed(c) && near(c))).then_some((i, of))
    })
}

/// What walks with the first publisher of `of` came to, for each of them.
/// `None` if one ended elsewhere.
fn for_each_alike(outcomes: Vec<Outcome>, of: &Alike<'_>) -> Option<Vec<Outcome>> {
    let mut out = Vec::new();
    for o in outcomes {
        let Outcome::Value(c, notes) = o else {
            return None;
        };
        let k = of.first()?.iter().position(|x| **x == c)?;
        for all in of {
            out.push(Outcome::Value((*all.get(k)?).clone(), notes.clone()));
        }
    }
    Some(out)
}

/// `declared`: the slot exists without a candidate too.
fn select_if(
    sources: &[Source],
    fact: &Fact,
    slot: Slot,
    declared: bool,
    visible: &dyn Fn(&str, &str) -> bool,
) -> Option<Selection> {
    let mut sorted: Vec<&Source> = sources.iter().collect();
    sorted.sort_by_key(|s| s.seq);
    let mut owned: Vec<Source> = sorted.into_iter().cloned().collect();
    // Visible publishers per source (existence), then the ones the walk
    // may use: more than MAX_TIES visible ones, or a source with more
    // publishers than were stored, is unknown (`tie_cap`) for this caller.
    let seen: Vec<Vec<u32>> = owned
        .iter()
        .map(|s| {
            if s.local {
                vec![0]
            } else {
                s.publishers
                    .iter()
                    .enumerate()
                    .filter(|(_, p)| visible(&p.repo_id, &p.ref_name))
                    .map(|(k, _)| u32::try_from(k + 1).unwrap_or(u32::MAX))
                    .collect()
            }
        })
        .collect();
    // Not all of these are stored, whoever asks.
    let cut: Vec<bool> = owned.iter().map(Source::is_capped).collect();
    let mut elig: Vec<Vec<u32>> = Vec::with_capacity(owned.len());
    for (s, el) in owned.iter_mut().zip(&seen) {
        let capped =
            !s.local && (el.len() > MAX_TIES || (s.is_capped() && !s.publishers.is_empty()));
        if capped {
            if !s.is_capped() {
                s.notes.push(PUBLISHER_CAP.into());
            }
            elig.push(Vec::new());
        } else {
            elig.push(el.clone());
        }
    }
    let by_seq: std::collections::HashMap<u32, usize> =
        owned.iter().enumerate().map(|(i, s)| (s.seq, i)).collect();
    // What a parent brings is there only with every POM on the way to it,
    // also when something nearer gives the version.
    let is_there = |c: &&Candidate| {
        let to = c.hops.iter().rposition(|h| h.role == "inherited");
        let way = c.hops.iter().take(to.map_or(0, |n| n + 1));
        way.map(|h| &h.at)
            .all(|at| visible(&at.repo_id, &at.ref_name))
    };
    let cands = fact.candidates.iter().filter(|c| c.slot == slot);
    let cands: Vec<&Candidate> = cands.filter(is_there).collect();

    // Existence: some candidate's own publisher (and the publishers it is
    // nested under) is visible.
    // A direct fact (declared in the module's own file) always exists.
    // A rule that applies to what something else lists does not count.
    let rule = |c: &Candidate| {
        c.hops
            .iter()
            .any(|h| h.role == "force" && h.note.as_deref() == Some(LISTED))
    };
    let at = |seq: u32| {
        let i = by_seq.get(&seq).copied()?;
        Some((owned.get(i)?, seen.get(i)?.as_slice()))
    };
    // What a profile gives is there with all that leads to its property, and
    // replaces the rest only then.
    let seen_over = |c: &&Candidate| {
        let mut over = c.over.iter().flatten();
        over.all(|t| on_a_seen_way(&at, Some(*t)))
    };
    let mut cands: Vec<&Candidate> = cands.into_iter().filter(seen_over).collect();
    let tops: BTreeSet<_> = cands
        .iter()
        .filter_map(|c| Some((c.rank, c.tie, c.over.as_ref()?)))
        .collect();
    cands.retain(|c| {
        let mut tops = tops.iter().filter(|t| (t.0, t.1) == (c.rank, c.tie));
        c.over.is_some() || !tops.any(|t| t.2.iter().all(|n| c.needs.contains(n)))
    });
    let mut given = givers(&fact.notes).peekable();
    if given.peek().is_some() && !given.any(|t| on_a_seen_way(&at, Some(t))) {
        return None;
    }
    let there = |c: &&Candidate| on_a_seen_way(&at, Some((c.rank, c.tie)));
    if !declared && !cands.iter().filter(|c| !rule(c)).any(there) {
        return None;
    }

    // From here on only what there is without the publishers that are not seen:
    // how candidates compare must not tell of any other.
    let mut told: Vec<Cow<'_, Candidate>> = Vec::with_capacity(cands.len());
    let mut open: Vec<Candidate> = Vec::new();
    for c in cands.into_iter().filter(there) {
        match as_told(c, &at) {
            Some(Cow::Owned(c)) if open.contains(&c) => {}
            Some(Cow::Owned(c)) => {
                open.push(c.clone());
                told.push(Cow::Owned(c));
            }
            Some(c) => told.push(c),
            None => {}
        }
    }
    let cands: Vec<&Candidate> = told.iter().map(|c| &**c).collect();

    let walked = |elig: Vec<Vec<u32>>| {
        let mut w = Walk {
            sources: &owned,
            cands: cands.clone(),
            combine: fact.combine,
            elig,
            by_seq: by_seq.clone(),
            worlds: 1,
            capped: false,
        };
        let mut world = vec![None; owned.len()];
        let outcomes = w.walk(0, &mut world, Vec::new(), Vec::new());
        (outcomes, w.capped)
    };
    // One walk stands for all publishers of a parent that list the fact alike.
    let alike = alike(&owned, &seen, &cut, &cands).and_then(|(i, of)| {
        let mut one = elig.clone();
        *one.get_mut(i)? = seen.get(i)?.iter().take(1).copied().collect();
        let (outcomes, capped) = walked(one);
        let all = for_each_alike(outcomes, &of).filter(|_| !capped)?;
        Some((all, capped))
    });
    let (outcomes, capped) = alike.unwrap_or_else(|| walked(elig));
    if capped {
        return Some(Selection {
            value: None,
            kind: ValueKind::Unresolved,
            source: "none".into(),
            reason: Some("tie_cap".into()),
            hops: Vec::new(),
            also: Vec::new(),
            notes: Vec::new(),
            scope: None,
        });
    }
    // Collapse the worlds.
    let mut sels: Vec<Selection> = outcomes
        .into_iter()
        .map(|o| match o {
            Outcome::Value(c, n) => to_selection(&c, norm_notes(n)),
            Outcome::End(n) => Selection {
                value: None,
                kind: ValueKind::Unresolved,
                source: "none".into(),
                reason: Some("no_version".into()),
                hops: fact
                    .declared_at
                    .iter()
                    .map(|c| Hop::new("declares", c.clone()))
                    .collect(),
                also: Vec::new(),
                notes: norm_notes(n),
                scope: None,
            },
        })
        .collect();
    sels.sort_by(|a, b| a.hops.cmp(&b.hops));
    let first = sels.first()?.clone();
    // One that says no scope has that of the fact.
    let scope = |s: &Selection| s.scope.unwrap_or(fact.scope);
    let agree = sels.iter().all(|s| {
        s.value == first.value
            && s.kind == first.kind
            && s.reason == first.reason
            && s.source == first.source
            && scope(s) == scope(&first)
    });
    if agree {
        let mut out = first;
        let mut also: BTreeSet<String> = BTreeSet::new();
        let mine: BTreeSet<String> = out.hops.iter().map(|h| h.at.render()).collect();
        let mut notes: BTreeSet<String> = out.notes.iter().cloned().collect();
        for s in sels.iter().skip(1) {
            for h in &s.hops {
                let r = h.at.render();
                if !mine.contains(&r) {
                    also.insert(r);
                }
            }
            notes.extend(s.notes.iter().cloned());
        }
        out.also = also.into_iter().collect();
        out.notes = notes.into_iter().collect();
        return Some(out);
    }
    let mut also: BTreeSet<String> = BTreeSet::new();
    let mut notes: BTreeSet<String> = BTreeSet::new();
    for s in &sels {
        for h in &s.hops {
            also.insert(h.at.render());
        }
        notes.extend(s.notes.iter().cloned());
    }
    Some(Selection {
        value: None,
        kind: ValueKind::Unresolved,
        source: "none".into(),
        reason: Some("ambiguous_source".into()),
        hops: Vec::new(),
        also: also.into_iter().collect(),
        notes: notes.into_iter().collect(),
        scope: None,
    })
}

/// Files the facts pass reads that no parser selects: `.mvn/maven.config`
/// (Maven user properties). Regular blobs only, each within the manifest
/// cap, at most 16 per snapshot.
pub fn extra_paths(
    entries: &[lanternfish_core::TreeEntry],
    limits: &crate::parser::Limits,
) -> Vec<(String, String)> {
    use lanternfish_core::EntryMode;
    entries
        .iter()
        .filter(|e| matches!(e.mode, EntryMode::Regular | EntryMode::Executable))
        .filter(|e| {
            e.size
                .is_some_and(|n| n <= limits.max_manifest_bytes.min(64 * 1024))
        })
        .filter_map(|e| {
            let p = e.path_str()?;
            (p == ".mvn/maven.config" || p.ends_with("/.mvn/maven.config"))
                .then(|| (p.to_string(), e.oid.clone()))
        })
        .take(16)
        .collect()
}

/// One snapshot's build-fact input (phase 1.5): parsed, pure, cacheable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FactsInput {
    /// POMs and `.mvn/maven.config`.
    pub maven: maven::MavenSnapshot,
    /// Gradle scripts, catalogs, properties, lockfiles, build-logic Kotlin.
    pub gradle: gradle::GradleSnapshot,
    /// Raw summaries for the lockfile ecosystems (npm, Go, NuGet, Python,
    /// Cargo), merged across their parser groups.
    pub eco: eco::EcoInput,
}

impl FactsInput {
    /// Read the facts input of one snapshot from its JVM parser files plus
    /// [`extra_paths`].
    pub fn from_files(
        snapshot: &SnapshotId,
        files: &[crate::parser::SourceFile],
        limits: &crate::parser::Limits,
    ) -> Self {
        let mfiles: Vec<crate::parser::SourceFile> = files
            .iter()
            .filter(|f| maven::wants(&f.path))
            .cloned()
            .collect();
        let gfiles: Vec<crate::parser::SourceFile> = files
            .iter()
            .filter(|f| gradle::wants(&f.path))
            .cloned()
            .collect();
        FactsInput {
            maven: maven::MavenSnapshot::from_files(snapshot, &mfiles, limits),
            gradle: gradle::GradleSnapshot::from_files(snapshot, &gfiles, limits),
            eco: eco::EcoInput::default(),
        }
    }

    /// An empty input (no JVM files).
    pub fn empty(snapshot: &SnapshotId) -> Self {
        Self::from_files(snapshot, &[], &crate::parser::Limits::DEFAULT)
    }

    /// The same content for another snapshot (cache reuse across refs).
    pub fn rebind(&mut self, snapshot: &SnapshotId) {
        self.maven.snapshot = snapshot.clone();
        self.gradle.snapshot = snapshot.clone();
    }
}

impl Default for FactsInput {
    fn default() -> Self {
        Self::empty(&SnapshotId {
            repo_id: String::new(),
            ref_name: String::new(),
            commit: String::new(),
        })
    }
}

/// Phase 2: every snapshot's facts, Maven then Gradle, in snapshot order.
/// Cross-repo parents, BOMs and platforms bind across all of `inputs` at
/// the exact version.
pub fn resolve_corpus(
    inputs: &[FactsInput],
    limits: &crate::parser::Limits,
) -> Vec<Vec<ModuleFacts>> {
    let msnaps: Vec<maven::MavenSnapshot> = inputs.iter().map(|i| i.maven.clone()).collect();
    let mc = maven::MavenCorpus::new(&msnaps, limits);
    inputs
        .iter()
        .enumerate()
        .map(|(si, i)| {
            let mut v = mc.resolve_snapshot(si);
            v.extend(i.gradle.resolve(Some((&mc, si)), limits));
            v
        })
        .collect()
}

/// [`select`] with every snapshot visible.
pub fn select_all(sources: &[Source], fact: &Fact, slot: Slot) -> Option<Selection> {
    select(sources, fact, slot, &|_, _| true)
}

#[cfg(test)]
mod eco_tests;
#[cfg(test)]
mod hidden_tests;
#[cfg(test)]
mod tests;
