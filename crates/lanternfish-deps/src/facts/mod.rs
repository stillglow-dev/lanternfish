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
pub mod locks;
pub mod manifests;
pub mod maven;
pub mod pins;
pub mod sample;
pub mod serve;
pub mod store;

use std::cmp::Ordering;
use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::model::{Ecosystem, Scope, SnapshotId};
use crate::version::{Scheme, Version};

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
/// change which rows are `confirmed` / `differs`. 6: the parsers note a
/// manifest that may declare more than its rows (a script that is applied,
/// code that adds a dependency, an import or a member that was not read),
/// and read Maven extensions and annotation processors, `mavenBom`, project
/// SDKs, `PackageDownload` and flit's metadata. 7: a Gradle plugin counts in
/// whatever way it is applied, `tool` lines of a `go.mod` and `protoc`
/// artifacts are read, and folders of workspace members that are links are
/// noted. 8: every form of a Gradle script that is not known to add nothing
/// is noted, and so are a build file under another name, an included build
/// that is not read and a project whose published name is computed. 9: the
/// catalogs of yarn and bun are read, an alias in a catalog and
/// `workspace:other@range` are rows of the real package, and so are the
/// requirements of a setup.cfg for pbr. 10: an entry of a catalog, an
/// override or an extension is only certain in a form that is understood
/// completely, the overrides of a `pnpm-workspace.yaml` are read, and
/// MSBuild conditions are decided for imports, properties and items alike.
/// 11: a value of a Gradle property is looked up in the order that Gradle
/// has and is certain only when every place that can set it is known; a
/// `version { ... }` block is read; a value of a POM that a profile,
/// another version of a parent or a second entry can change is not certain,
/// and a BOM is read with its own properties. 12: npm and Cargo lockfiles
/// are read and joined with their manifests ([`locks`]); the workspace of a
/// Cargo package or an npm package is the one that the tool finds, so a
/// package can move to another one, and its versions with it; and a lockfile
/// that the build was told not to read is noted. That was made beside 6 to
/// 11 and still wrote 5, so no graph with a lower number has all of it. 13:
/// a package of npm has the name that is in its folder or that an override
/// gives it, hooks of pnpm, plugins of yarn and other roots that a package
/// can have are noted, and what an MSBuild condition decides is marked; a
/// Gradle property is certain only where no other project can set it, and the
/// options in `.mvn/maven.config` are read. That was made beside 12 and still
/// wrote 11. 14: the join with an npm lockfile reads a range by the steps of
/// npm and holds the address of an entry to its version. That was made beside
/// 13 and still wrote 5. 15: every ecosystem's own version order and range
/// rules (`crate::version`) decide how a lock relates to a declaration, and
/// what cannot be compared is `lock_unchecked`. That was made beside 6 to 14
/// and wrote 6. 16: a Python package that comes from a URL or a path says so
/// with its version, a `replace` counts for an `// indirect` requirement too, a
/// lockfile in a format of a version that is not known is not read, and a
/// `Pipfile` is noted. That was made beside 13 to 15 and wrote 13. 17: F#
/// projects have the packages that the SDK adds, a note on an imported file is
/// one on the project too, files of NuGet are read whatever the case of their
/// names, and `npm:2` is the package `2`, in the row and in the lockfile. That
/// was made beside 12 to 16 and wrote 12. 18: a Gradle project that the
/// settings move has a certain value only when its place is known, a value
/// that a statement gives which need not run is not certain, and a parent or
/// BOM outside of the repository makes the imports after it uncertain. That
/// was made beside 13 to 17 and wrote 11. 19: a comparison with what is
/// published goes by the tool that resolves, Maven's or Gradle's; the highest
/// of several Gradle minimums and the rank of forks do not depend on the order
/// of the input; Python's `===` is checked by the text; and npm refuses a range
/// that ends above its largest number. That was made beside 7 to 18 and wrote
/// 6. 24: the join of npm and Cargo lockfiles goes by the rules of version 7
/// ([`locks::LOCK_VERSION`]). That was made beside 17 to 19 and wrote 16. 25:
/// the packages that the .NET SDK adds have a row or the project has a note,
/// and so for a project SDK that is a package; an imported file that is not
/// given to the reader is noted on the project; every old project has the rows
/// of the `packages.config` beside it; pnpm 11 does not read `resolutions`, and
/// what Rush sets for pnpm is noted. The packages of the .NET SDK are those of
/// SDK 8, 9, 10 and 11, and a row is certain only where all of them agree: a
/// target framework is read as NuGet reads it (`netstandard20`), a project that
/// may need packages for a platform is noted, the Windows SDK, the runtime for
/// the browser and the package for components of ASP.NET follow the properties
/// and items that choose them, the packages of
/// `Microsoft.Build.CentralPackageVersions` and the properties of a
/// `Directory.Build.rsp` are noted, and pnpm before 10.5.1 does not read the
/// overrides of a `pnpm-workspace.yaml`. An override in the `package.json` of
/// the root takes the place of all in the `pnpm-workspace.yaml` up to pnpm 10,
/// a single file has the package for trimming only with its analyzer, the
/// Windows SDK is certain where every SDK has its version, a web project for
/// the browser, the host for a library and the lists of the SDK that a
/// repository changes are followed, and `IsAotCompatible` and `IsTestProject`
/// of a `Directory.Build.targets` make no note. That was made beside 18 to 24,
/// and wrote 18, 21 and 25 for its parts. 35: all of these together, and the
/// compiler to native code or the tools for the browser that a repository gives
/// a framework for which the SDK has none, and `EffectiveAnalysisLevel` counts
/// for the analyzer of a single file. 39: those rules and the join by the rules of
/// version 9 of [`locks::LOCK_VERSION`] (8 was made beside 24 to 35 and wrote 24);
/// what Rush sets is noted on every package below a `rush.json` that is not read,
/// and a `.npmrc` that is not read can name hooks of pnpm; and
/// `AnalysisLevelPrefix` counts for the analyzer of a single file.
/// 20: a Maven package that a chain writes in two ways is not certain when
/// one is in a profile, when it is a dependency, or when a parent is not here
/// and the name has a property; the import of a BOM in a profile counts; and a
/// Gradle project has the values of the folders that the settings give its
/// parents. 22: a script counts for each build that can have its folder, and so
/// does an `include` in a loop; what a root script gives others after it has
/// one of them evaluated is not certain there; a row for projects that have
/// no script has the value of these; and a Maven dependency whose name has a
/// property is not certain below a parent that is not here, and is below one
/// of the corpus that writes no other entry for it. That was made beside 21
/// and wrote 20. 34: a variable of a Gradle script has the value of the
/// project of the script, also in a block for another one; of two Maven
/// dependencies for one file none is certain, also when only the type or the
/// classifier is written in two ways; neither is a dependency of a plugin
/// that another place gives another version; and a managed entry without a
/// version hides what stands behind it. 40: the rules of 34, which were made
/// beside 20 to 39, together with those of 39; a Maven plugin that a parent
/// does not hand down is none of its children, one of a profile has the version
/// of its POM, and one to which every place gives the same version has that; an
/// annotation processor does not hang on a parent for a property in its name;
/// `test-jar` with an empty classifier is the main jar; and in Gradle
/// `configure(rootProject)` is for the root, and `buildSrc` and an included
/// folder without a settings script are builds of their own.
/// 42: the rules of 40 together with those of another line of changes, which was
/// made beside 17 to 40 and had numbers of its own. Its 17: a uv,
/// rye or Gradle workspace that can have a member in a submodule is noted, as
/// npm's and Cargo's are, and so is a submodule at a path that is not UTF-8.
/// 18: so are a Gradle plugin whose sources can be in a link or a submodule
/// below `buildSrc` or an included build, and a project of `includeFlat` that
/// is one; a submodule whose path has a U+FFFD of its own has its edge. 19:
/// one rule for Gradle build logic of which any part is in a link or a
/// submodule notes every script that can use it, whatever version a plugin
/// has there, and so does a `buildSrc` with other folders of sources. 27: what
/// such logic can add to another project, or by a Kotlin function with a name
/// of Gradle's own, is noted; so are a helper of an included build whose
/// sources are not looked at, and a plugin with a version where an included
/// build registers some by computed ids. 20 to 26 were given to changes made
/// beside that one. 36: a note on Gradle build logic that is not read is only
/// made where Gradle has the logic (not on settings for a build that they
/// include outside of `pluginManagement`, nor on the scripts of the build
/// itself), and one is made for a helper of a library that the logic takes from
/// an included build, for one beside a plugin with `apply false`, and for a
/// project that a closure is given and hands on. 28 to 35 were given to changes
/// made beside this one. New in 42: what the .NET SDK adds to a project has a
/// source of its own, and an imported BOM gives a Maven plugin no version;
/// and a helper of an included build that is not in the repository is noted, but no
/// link beside logic that only reads its sources, nor what is made with a build
/// that has settings plugins alone; and in a Kotlin script beside logic that is
/// away a name counts as Gradle's in fewer places (`project.include("x")`,
/// `java { args("x") }`, `format("x")`); and an autoinstaller of Rush is not noted
/// beside a `rush.json` that is not read. The join of lockfiles goes by the rules
/// of version 10.
/// 51: the rules of 42 together with those of a line that was made beside 20 to
/// 42 and had two numbers of its own. Its 33: a row that a filter of the
/// projects may leave out is marked, and a function of the Gradle settings that
/// makes a project from its folder is followed. Its 41: the mark is also set
/// where the receiver of a `configure` is not read, or where the settings give
/// projects other names; a publication that a filter leaves open stays, with a
/// note; and `subprojects` in a block for another project are those of that
/// project. New in 51: a block of a Gradle script for other projects gives these
/// its rows, values and plugins, whichever script has it, and is marked when it may
/// have none to run for; the scope of a row does not come from the name of a
/// project; names that a script applied by the settings gives are not known. In
/// Maven a plugin without a version in a parent takes that of a `<plugins>` further
/// up, a list of annotation processors can be put together with that of a parent,
/// and a profile can make two entries one by a property in their names. 21, 23, 26 to 32, 36 to 38 and 43 to 50 are left out: other changes
/// that are not in here can have them.
/// 54: a declaration behind a condition is one of the projects for which that
/// holds, and marked where it is not read, in Gradle and in MSBuild; so are the
/// rows of a convention script that is applied behind one, and a block that waits
/// for a plugin is for the projects that have it; and the publications that a
/// Gradle script declares are read one by one, with their names, also for
/// projects without a script. The join of lockfiles goes by the rules of
/// version 11. 52 and 53 were given
/// to changes made beside this one.
/// 56: a script that is applied in a block is one for the projects of that, in
/// Gradle; an `else` on the line of its `if` has the other condition, and a block
/// for projects inside another one that of the block around for the projects it is
/// reached from; what a module says of a shared publication wins; the plugin for
/// plugins publishes a marker for each; a plugin without a publication and a group
/// of the root project give no certain name; and in MSBuild a condition on the one
/// framework of a project is read. 55 is left out.
/// 59: the group and the version of a Gradle project are those of the last
/// statement that Gradle runs for it, and not known where that is not read or its
/// place is open; the version of the root is not handed on; each plugin that a
/// project registers has its marker, also in a block for another project; a name
/// of a publication that is worked out is never a part of it, and one that is
/// given outside of its block counts; what only projects without a script use has
/// a row; and `dependencyManagement` of the Spring plugin is no use. 57 and 58 are
/// left out.
/// 74: what a block that runs later applies, calls or sets in a Gradle script counts
/// from there on only; projects are taken in the order of Gradle; each build uses its
/// own convention plugin of an id; every project applies its own script of a name,
/// however many there are; the publications of a project are read by each way that
/// leads to them; and a form that is not read, or more of something than is looked at,
/// leaves a name, a group or a version open. 60 to 73 are left out.
/// 78: these rules together with those of three lines that were made beside them.
/// One was made beside 6 to 74 and wrote 6: one BOM imported twice counts as in
/// Maven, by its key as it is written, and is `declared_twice` where a parent in
/// another repository or a profile decides which one stays; and an import is one of
/// a type that can be `pom`. The second is of Gradle builds, was made beside 19 to
/// 76, and says who has a dependency and at which versions (`jvm/gradle_rows.rs`).
/// Its 7: of several Gradle minimums the one that Gradle takes is the highest
/// (`1.2.3` over `1.2-4`), a declared Gradle version is a minimum for what is
/// published too, and `strictly`, `reject` and `force` are kept with it. 8: Gradle
/// keeps a release over a snapshot of its numbers (`1.5` over `1.5-1-SNAPSHOT`), and
/// a catalog's `reject` list and `rejectAll`, and what the closure of
/// `platform(...)` and the like says, are kept with the version. 23: all that a
/// Gradle module says of a package is compared with what is published
/// (`bf_together`), what stands under a condition or is computed is not known, and a
/// timestamped snapshot counts as one. 32: a script applied by path is read wherever
/// the path can be known, blocks for other projects count for the projects they
/// name, a variable has each value it can be given, a configuration counts where
/// another extends it, and a fact and the comparison go by the same forced versions.
/// 44: a rule of a Gradle build counts for the projects and configurations that its
/// closure is run on, may hold for any where that is not read, and leaves other
/// packages alone where it names its own. 53: a rule counts for less than everything
/// only where each token of it is in one of the forms that are written down
/// (`jvm/gradle_forms.rs`), each branch of it counts for the packages that come to
/// it, projects without a script go by the rules for them, and an enforced platform,
/// Spring's dependency management and the projects of builds that are run together
/// leave the versions that they can reach open. 57: a project of a Gradle build has
/// the name, the path and the folder that its settings give it
/// (`jvm/gradle_layout.rs`), and what goes by one that is not known is open; a text
/// with a value in it is compared as Groovy or Kotlin does it; and projects without
/// a script count beside those with one. 70: loops and functions of settings are
/// followed, a project beside its settings or with some of its own goes by the build
/// that includes it, one of two builds by both, and a row that rests on a project
/// that is not known is open. 72: settings are run by a closed list of forms, and
/// what is not on it leaves open what it can change; lists of projects, conditions
/// in one another, and what leaves a block early say which projects a row or a rule
/// is for. 76: what a loop of settings includes is never passed over, and a
/// condition holds for each name that stands for the project or for the text that it
/// asks.
/// The third is of Python, was made beside 17 to 76 and had numbers of its own. Its
/// 17: a Python package that uv takes from several places has a row for each, or a
/// note; the value that a `replace` gives an `// indirect` requirement is in its row;
/// and a package that a lockfile takes from a folder has a row. 18: each of two
/// requirements on one line has a row for each place, and so has each entry of a list
/// of Poetry; a build requirement keeps its extras and gives a locked package no
/// scope; and an override of uv is noted. 26: one entry of Poetry is read as a list
/// of them, its place counts for `[project]` too, a requirement for versions of
/// Python that the project leaves out has no value, and a source of uv can be the
/// workspace or a URL of an override. 37: each version of a package in a lockfile has
/// the scope of what needs it, a uv workspace is for the versions of Python of all
/// its projects, and a note on the place of a package has a code of its own. 35 and
/// 36 were taken beside it. 43: a version in a `uv.lock` or `poetry.lock` has a row
/// for each scope that needs it, on some version of Python and platform, and says so
/// when there is none; a requirement stands for every version that it can get; and
/// the extras of a package are followed. 38 to 42 were taken beside it. 52: a version
/// in a `poetry.lock` without groups is certain only when it is there whichever
/// Poetry reads the lockfile, optional packages have a say in it, and one that a
/// group or an extra brings may be there at run time; a release of a platform tells
/// environments apart; the `environments` of uv count for what is declared; and the
/// note on another version is for another version only. 44 to 51 were taken beside
/// it. 55: where versions of uv compare a release or the name of a platform
/// differently, or versions of Poetry differ on what is optional, the version of the
/// tool decides; a declaration says of a locked version what the rows of the lockfile
/// say; and a pin of a requirements file that differs from the lockfile is noted
/// again. 53 and 54 were taken beside it. 58: what an extra of a `poetry.lock`
/// without groups brings is told apart for each version of Poetry, by names or by the
/// markers on the way; what a group needs too is not there at run time for that; and
/// past any limit on the comparisons of a lockfile what rests on them is not certain.
/// 56 and 57 were taken beside it. 71: an optional package of a `poetry.lock` that is
/// named again goes by the marker of its extra, a version that the lockfile has twice
/// has one answer, a category does not say that something is installed, and what only
/// a Poetry installs that chooses the versions again has a row. 59 to 70 were taken
/// beside it. 73: the extras of its own package that an extra of a `poetry.lock`
/// names are followed, as Poetry from 2.1 on does; a version that only a Poetry
/// installs that goes by the groups of the lockfile is not certain; and an entry from
/// a URL, a repository or a path is there for what names it. 72 was taken beside it.
/// 75: where nothing names such a place the highest version is there, wherever it is
/// from; each entry of a list with a place in it counts under its own marker; and a
/// version that is open since the limit of steps was reached says so. 74 was taken
/// beside it. 77: what may be there makes no other version of a `poetry.lock`
/// certain; the table of Poetry narrows what `[project]` lists and asks for nothing
/// beside it; places are compared as Poetry compares them; and what only a Poetry
/// installs that chooses among several versions again has a row. 76 was taken beside
/// it.
/// 79: with more entries in the table of Poetry than are looked at for a list of
/// `[project]`, it is not certain which of them counts. And a condition in a loop of a
/// Gradle script counts for the projects that its texts name, one that looks if a
/// project is there is told from one on its name, and a `\` goes on with a line.
/// 80: a publication whose call has no closing bracket gets nothing from the start of
/// the script. And where requirements files include each other in a circle, there is
/// no note of a chain that is too deep for a file that was read on a shorter way.
/// And what the parents of a Maven build manage is stored for its modules up to a
/// number of rows for the snapshot; a module without it says `managed_cap`.
/// There is a limit to what the modules of a snapshot follow of requirements files,
/// and one that is over it has a note.
/// Raise it with every change of these rules: only facts of the same version
/// are served ([`store::build_facts_missing`]).
pub const RESOLVER_VERSION: &str = "80";

/// The note on the fact of a Maven plugin. An import brings the
/// `<dependencyManagement>` of a BOM only, so no BOM, here or not, has a say in
/// the version of one.
pub const PLUGIN: &str = "plugin";

/// The reason of a value that another entry for the same package can change.
pub const DECLARED_TWICE: &str = "declared_twice";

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
/// Ceiling on sources per module, all publishers together. Per-publisher
/// budgets ([`MAX_SOURCES`]) come first; this one is the memory bound and
/// is reported as `corpus_cap`.
pub const MAX_SOURCES_TOTAL: usize = 2048;
/// Publisher choices the selector explores per fact before it gives up
/// with `tie_cap` (the bounded stand-in for the query-time recompute).
pub const MAX_WORLDS: usize = 64;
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

impl Source {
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
            unless: Vec::new(),
            scope: None,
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
    /// The publishers that together can give the fact another value: where
    /// every one of them is the publisher in use, the value is unresolved
    /// (`declared_twice`). One that is not visible changes nothing, as if it
    /// were not there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unless: Vec<(u32, u32)>,
    /// The scope the supplying entry gives (a Maven managed entry's
    /// `<scope>`), when it can differ from candidate to candidate: the
    /// caller sees the selected candidate's, never a hidden one's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<Scope>,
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
    /// The fact is that of a [`PLUGIN`].
    plugin: bool,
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
            // The parents come before every import.
            if self.plugin && s.kind == SourceKind::Bom {
                break;
            }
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
                            return vec![Outcome::Value(
                                s.unknown_candidate(Slot::Build, s.seq),
                                notes,
                            )];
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
            let here: Vec<&'a Candidate> = self
                .cands
                .iter()
                .copied()
                .filter(|c| c.rank == s.seq && c.tie == tie)
                .collect();
            let mut applicable: Vec<&'a Candidate> = Vec::new();
            for c in here {
                let mut ok = true;
                for &(nseq, ntie) in &c.needs {
                    let Some(ni) = self.idx(nseq) else {
                        ok = false;
                        break;
                    };
                    let nel = self.elig.get(ni).cloned().unwrap_or_default();
                    if nel.is_empty() {
                        // Computed from an unknown source: answer as the
                        // resolver does when that source is absent.
                        let Some(ns) = self.sources.get(ni) else {
                            ok = false;
                            break;
                        };
                        let mut unknown = ns.unknown_candidate(Slot::Build, ns.seq);
                        // The scope is what the entry itself says.
                        unknown.scope = c.scope;
                        return vec![Outcome::Value(unknown, notes)];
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
                if !ok {
                    continue;
                }
                let mut twice = !c.unless.is_empty();
                for &(nseq, ntie) in &c.unless {
                    let ni = self.idx(nseq);
                    let nel = ni.and_then(|ni| self.elig.get(ni)).cloned();
                    let (Some(ni), Some(nel)) = (ni, nel.filter(|e| e.contains(&ntie))) else {
                        twice = false;
                        break;
                    };
                    match world.get(ni).copied().flatten() {
                        Some(t) if t == ntie => {}
                        Some(_) => {
                            twice = false;
                            break;
                        }
                        None if nel.len() == 1 => {
                            if let Some(w) = world.get_mut(ni) {
                                *w = Some(ntie);
                            }
                        }
                        None => return self.branch(i, ni, &nel, world, notes, lower),
                    }
                }
                if twice {
                    let mut c = c.clone();
                    c.value = None;
                    c.kind = ValueKind::Unresolved;
                    c.reason = Some(DECLARED_TWICE.into());
                    return vec![Outcome::Value(c, notes)];
                }
                applicable.push(c);
            }
            for n in &s.notes {
                if n != CAP_SENTINEL && n != PUBLISHER_CAP && n != TWICE {
                    notes.push(n.clone());
                }
            }
            if let Some(p) = (tie as usize)
                .checked_sub(1)
                .and_then(|k| s.publishers.get(k))
            {
                notes.extend(p.notes.iter().cloned());
            }
            if !applicable.is_empty() {
                let lowering = self.combine == Combine::MaxLowerBound;
                let decisive: Vec<&'a Candidate> = applicable
                    .iter()
                    .copied()
                    .filter(|c| !(lowering && c.kind == ValueKind::Range))
                    .collect();
                if lowering {
                    lower.extend(
                        applicable
                            .iter()
                            .copied()
                            .filter(|c| c.kind == ValueKind::Range),
                    );
                }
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

/// The one of `bounds` that Gradle takes when all are asked for, and the texts that are not
/// certain to be at or below it: what is no version, and what Gradle's rule
/// has no order for.
fn highest<'c>(bounds: &[(&'c Candidate, &str)]) -> (Option<&'c Candidate>, BTreeSet<String>) {
    let mut open: BTreeSet<String> = BTreeSet::new();
    let mut read: Vec<(&Candidate, &str, Version)> = Vec::new();
    for (c, bare) in bounds {
        match Version::read(Scheme::Gradle, bare) {
            Some(v) => read.push((c, bare, v)),
            None => {
                open.insert(bare.to_string());
            }
        }
    }
    // One pass finds the one that is above all others, the first of equals.
    // When there is none, the pass over the texts in order picks one that
    // does not depend on the order of the candidates.
    for sorted in [false, true] {
        if sorted {
            read.sort_by_key(|(_, bare, _)| *bare);
        }
        let mut read_in_turn = read.iter();
        let Some(mut best) = read_in_turn.next() else {
            break;
        };
        for next in read_in_turn {
            if next.2.wins_over(&best.2) == Some(Ordering::Greater) {
                best = next;
            }
        }
        let beside: Vec<&str> = read
            .iter()
            .filter(|(_, _, v)| {
                !matches!(v.wins_over(&best.2), Some(Ordering::Less | Ordering::Equal))
            })
            .map(|(_, bare, _)| *bare)
            .collect();
        if beside.is_empty() || sorted {
            open.extend(beside.into_iter().map(str::to_string));
            return (Some(best.0), open);
        }
    }
    (None, open)
}

/// `>=max` over range candidates whose value is `>=v` (or a bare version);
/// incomparable bounds are listed, sorted.
fn max_lower_bound(cs: &[&Candidate]) -> Candidate {
    let mut hops: Vec<Hop> = cs.iter().flat_map(|c| c.hops.iter().cloned()).collect();
    let bare = |c: &&'_ Candidate| -> String {
        let raw = c.value.as_deref().unwrap_or("");
        raw.trim_start_matches(">=").trim().to_string()
    };
    let texts: Vec<String> = cs.iter().map(bare).collect();
    let bounds: Vec<(&Candidate, &str)> = cs
        .iter()
        .zip(&texts)
        .map(|(c, bare)| (*c, bare.as_str()))
        .collect();
    let (best, incomparable) = highest(&bounds);
    hops.sort();
    hops.dedup();
    hops.truncate(MAX_HOPS);
    let base = best.cloned().or_else(|| cs.first().map(|c| (*c).clone()));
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
            unless: Vec::new(),
            scope: None,
        };
    };
    let mut parts: Vec<String> = Vec::new();
    if let Some(c) = best {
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
    let mut elig: Vec<Vec<u32>> = Vec::with_capacity(owned.len());
    for (s, el) in owned.iter_mut().zip(&seen) {
        let capped = !s.local
            && (el.len() > MAX_TIES
                || (s.notes.iter().any(|n| n == PUBLISHER_CAP) && !s.publishers.is_empty()));
        if capped {
            if !s.notes.iter().any(|n| n == PUBLISHER_CAP) {
                s.notes.push(PUBLISHER_CAP.into());
            }
            elig.push(Vec::new());
        } else {
            elig.push(el.clone());
        }
    }
    let by_seq: std::collections::HashMap<u32, usize> =
        owned.iter().enumerate().map(|(i, s)| (s.seq, i)).collect();
    let cands: Vec<&Candidate> = fact.candidates.iter().filter(|c| c.slot == slot).collect();

    // Existence: some candidate's own publisher (and the publishers it is
    // nested under) is visible.
    // A direct fact (declared in the module's own file) always exists.
    let exists = fact.declared_at.is_some()
        || cands.iter().any(|c| {
            let Some(&i) = by_seq.get(&c.rank) else {
                return false;
            };
            let Some(el) = seen.get(i) else {
                return false;
            };
            if !el.contains(&c.tie) {
                return false;
            }
            let mut cur = owned.get(i).and_then(|s| s.under);
            let mut guard = 0;
            while let Some((pseq, ptie)) = cur {
                guard += 1;
                if guard > MAX_SOURCES {
                    return false;
                }
                let Some(&pi) = by_seq.get(&pseq) else {
                    return false;
                };
                if !seen.get(pi).is_some_and(|e| e.contains(&ptie)) {
                    return false;
                }
                cur = owned.get(pi).and_then(|s| s.under);
            }
            true
        });
    if !exists {
        return None;
    }

    let mut w = Walk {
        sources: &owned,
        cands,
        combine: fact.combine,
        elig,
        by_seq,
        worlds: 1,
        capped: false,
        plugin: fact.notes.iter().any(|n| n == PLUGIN),
    };
    let mut world = vec![None; owned.len()];
    let outcomes = w.walk(0, &mut world, Vec::new(), Vec::new());
    if w.capped {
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
    let agree = sels.iter().all(|s| {
        s.value == first.value
            && s.kind == first.kind
            && s.reason == first.reason
            && s.source == first.source
            && s.scope == first.scope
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
    let mut all: Vec<Vec<ModuleFacts>> = inputs.iter().map(|_| Vec::new()).collect();
    let found = each_module(inputs, limits, |si, m| {
        if let Some(of) = all.get_mut(si) {
            of.push(m);
        }
        Ok::<(), std::convert::Infallible>(())
    });
    match found {
        Ok(()) => all,
        Err(never) => match never {},
    }
}

/// [`resolve_corpus`] for one module after the other, each with the index of its
/// snapshot: the facts of a whole corpus are never held at once.
pub fn each_module<E>(
    inputs: &[FactsInput],
    limits: &crate::parser::Limits,
    mut of: impl FnMut(usize, ModuleFacts) -> Result<(), E>,
) -> Result<(), E> {
    let msnaps: Vec<maven::MavenSnapshot> = inputs.iter().map(|i| i.maven.clone()).collect();
    let mc = maven::MavenCorpus::new(&msnaps, limits);
    for (si, i) in inputs.iter().enumerate() {
        for m in mc.modules_of(si) {
            of(si, m)?;
        }
        for m in i.gradle.resolve(Some((&mc, si)), limits) {
            of(si, m)?;
        }
    }
    Ok(())
}

/// [`select`] with every snapshot visible.
pub fn select_all(sources: &[Source], fact: &Fact, slot: Slot) -> Option<Selection> {
    select(sources, fact, slot, &|_, _| true)
}

#[cfg(test)]
mod eco_tests;
#[cfg(test)]
mod tests;
