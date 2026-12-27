//! The dependency-graph data model (design: `docs/design/depgraph.md` §4).
//!
//! Every fact (module, publication, dependency, diagnostic) carries a
//! [`Provenance`]; together with the [`SnapshotId`] of the [`ParseOutput`]
//! it was emitted in, that is `(repo, ref, commit, path, line, blob)` — enough
//! for an agent to cite `repo@ref:path#Lline`.
//!
//! [`ParseOutput`]: crate::parser::ParseOutput

use std::fmt;

use serde::{Deserialize, Serialize};

/// A package ecosystem: the namespace a [`Coordinate`] lives in. Build tools
/// (Gradle, pnpm, yarn, ...) are recorded separately as [`BuildSystem`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Ecosystem {
    /// Maven coordinates, produced and consumed by Maven and Gradle.
    Maven,
    /// npm registry names, produced and consumed by npm, pnpm, yarn and bun.
    Npm,
    /// Go module paths.
    Go,
    /// crates.io crate names.
    Cargo,
    /// PyPI project names.
    Pypi,
    /// NuGet package ids.
    Nuget,
    /// Bazel module names (`MODULE.bazel`).
    Bazel,
    /// A git submodule, identified by its canonical clone URL.
    GitSubmodule,
}

impl Ecosystem {
    /// Every ecosystem, in declaration order.
    pub const ALL: [Ecosystem; 8] = [
        Ecosystem::Maven,
        Ecosystem::Npm,
        Ecosystem::Go,
        Ecosystem::Cargo,
        Ecosystem::Pypi,
        Ecosystem::Nuget,
        Ecosystem::Bazel,
        Ecosystem::GitSubmodule,
    ];

    /// Stable lowercase name, as used in storage and on the CLI.
    pub fn as_str(self) -> &'static str {
        match self {
            Ecosystem::Maven => "maven",
            Ecosystem::Npm => "npm",
            Ecosystem::Go => "go",
            Ecosystem::Cargo => "cargo",
            Ecosystem::Pypi => "pypi",
            Ecosystem::Nuget => "nuget",
            Ecosystem::Bazel => "bazel",
            Ecosystem::GitSubmodule => "git-submodule",
        }
    }
}

impl fmt::Display for Ecosystem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Ecosystem {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ecosystem::ALL
            .into_iter()
            .find(|e| e.as_str() == s)
            .ok_or_else(|| format!("unknown ecosystem {s:?}"))
    }
}

/// The tool that builds a [`Module`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BuildSystem {
    /// Maven.
    Maven,
    /// Gradle.
    Gradle,
    /// npm.
    Npm,
    /// pnpm.
    Pnpm,
    /// yarn.
    Yarn,
    /// bun.
    Bun,
    /// The go command.
    Go,
    /// Cargo.
    Cargo,
    /// A PEP 517 backend, setuptools, poetry, uv or requirements files.
    Python,
    /// MSBuild / dotnet.
    Msbuild,
    /// Bazel (bzlmod).
    Bazel,
    /// git itself (submodules).
    Git,
}

/// A package identity within an ecosystem. `name` is normalized with
/// [`normalize_name`]; the raw spelling stays on the fact that mentioned it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Coordinate {
    /// The namespace.
    pub ecosystem: Ecosystem,
    /// Normalized name: `group:artifact` (maven), `@scope/name` (npm), module
    /// path (go), crate name (cargo), PEP 503 name (pypi), lowercased id
    /// (nuget), module name (bazel) or canonical URL (git-submodule).
    pub name: String,
}

impl Coordinate {
    /// Build a coordinate, normalizing `raw` for its ecosystem.
    pub fn new(ecosystem: Ecosystem, raw: &str) -> Self {
        Coordinate {
            ecosystem,
            name: normalize_name(ecosystem, raw),
        }
    }
}

impl fmt::Display for Coordinate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.ecosystem, self.name)
    }
}

/// Per-ecosystem name normalization (design §4.2).
pub fn normalize_name(ecosystem: Ecosystem, raw: &str) -> String {
    let raw = raw.trim();
    match ecosystem {
        Ecosystem::Maven | Ecosystem::Go | Ecosystem::Bazel => raw.to_string(),
        Ecosystem::Npm | Ecosystem::Nuget => raw.to_lowercase(),
        Ecosystem::Cargo => raw.to_lowercase().replace('_', "-"),
        Ecosystem::Pypi => {
            let mut out = String::with_capacity(raw.len());
            let mut in_sep = false;
            for c in raw.chars() {
                if matches!(c, '-' | '_' | '.') {
                    if !in_sep {
                        out.push('-');
                    }
                    in_sep = true;
                } else {
                    out.extend(c.to_lowercase());
                    in_sep = false;
                }
            }
            out
        }
        Ecosystem::GitSubmodule => canonical_git_url(raw),
    }
}

/// Why a normalized coordinate name is not a well-formed name of its
/// ecosystem (`None` when it is). Applied before a row is classified
/// `External`, so garbage from hostile or malformed manifests becomes
/// `Unresolved` with this reason instead of a fake registry package.
pub fn name_error(ecosystem: Ecosystem, name: &str) -> Option<String> {
    const MAX: usize = 512;
    if name.is_empty() {
        return Some("empty name".into());
    }
    if name.len() > MAX {
        return Some(format!("name longer than {MAX} bytes"));
    }
    let word = |s: &str, extra: &[u8]| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
    };
    let bad = |why: &str| Some(format!("{why}: {name:?}"));
    match ecosystem {
        Ecosystem::Maven => {
            let parts: Vec<&str> = name.split(':').collect();
            match parts.as_slice() {
                [g, a] if word(g, b"._-") && word(a, b"._-") => None,
                [_, _] => bad("group or artifact is not [A-Za-z0-9._-]+"),
                _ => bad("not group:artifact"),
            }
        }
        Ecosystem::Npm => {
            let ok_part = |p: &str| word(p, b"-._~") && !p.starts_with(['.', '_']);
            let ok = match name.strip_prefix('@') {
                Some(rest) => {
                    matches!(rest.split_once('/'), Some((sc, n)) if ok_part(sc) && ok_part(n) && !n.contains('/'))
                }
                None => ok_part(name) && !name.contains('/'),
            };
            if ok {
                None
            } else {
                bad("not an npm package name")
            }
        }
        Ecosystem::Go => {
            let ok = word(name, b"._~/+-")
                && !name.starts_with(['/', '.', '-'])
                && !name.ends_with('/')
                && !name
                    .split('/')
                    .any(|s| s.is_empty() || s == "." || s == "..");
            if ok {
                None
            } else {
                bad("not a Go module path")
            }
        }
        Ecosystem::Cargo => {
            if word(name, b"_-") && name.len() <= 64 {
                None
            } else {
                bad("not a crate name")
            }
        }
        Ecosystem::Pypi => {
            if word(name, b"-") && !name.starts_with('-') && !name.ends_with('-') {
                None
            } else {
                bad("not a PEP 508 project name")
            }
        }
        Ecosystem::Nuget => {
            if word(name, b"._-") {
                None
            } else {
                bad("not a NuGet package id")
            }
        }
        Ecosystem::Bazel => {
            if word(name, b"._-") {
                None
            } else {
                bad("not a Bazel module name")
            }
        }
        Ecosystem::GitSubmodule => None,
    }
}

/// Canonical form of a clone URL, used to match `.gitmodules` URLs against
/// the manifest's `clone_url`: scheme, userinfo, a trailing `/` and `.git`
/// are stripped, the host is lowercased, and `git@host:path` becomes
/// `host/path`.
pub fn canonical_git_url(raw: &str) -> String {
    let s = raw.trim();
    let s = match s.split_once("://") {
        Some((_, rest)) => rest,
        None => s,
    };
    let s = match s.split_once('@') {
        Some((user, rest)) if !user.contains('/') => rest,
        _ => s,
    };
    let s = s.trim_end_matches('/');
    let s = s.strip_suffix(".git").unwrap_or(s);
    let (host, path) = match s.find(['/', ':']) {
        Some(i) => (&s[..i], s[i + 1..].trim_start_matches('/')),
        None => (s, ""),
    };
    // `host:8443/path`: drop the port.
    let path = match path.split_once('/') {
        Some((port, rest)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => rest,
        _ => path,
    };
    let host = host.to_lowercase();
    if path.is_empty() {
        host
    } else {
        format!("{host}/{path}")
    }
}

/// The partition key of the graph: one repo at one ref at one commit. The
/// spike builds the default branch only; the key already allows any ref.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SnapshotId {
    /// Manifest `repo_id`.
    pub repo_id: String,
    /// Full ref name, e.g. `refs/heads/main`.
    pub ref_name: String,
    /// Commit the ref was pinned to.
    pub commit: String,
}

/// Where a fact came from, within its snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Provenance {
    /// Path of the file, relative to the root tree.
    pub path: String,
    /// 1-based line of the declaring construct; `None` when the fact has no
    /// single line (e.g. a module implied by a file's existence).
    pub line: Option<u32>,
    /// Blob id of the file (extraction cache key).
    pub blob_oid: String,
}

impl Provenance {
    /// `repo@ref:path#Lline`, suitable for an agent to cite.
    pub fn cite(&self, snapshot: &SnapshotId) -> String {
        let r = snapshot
            .ref_name
            .strip_prefix("refs/heads/")
            .unwrap_or(&snapshot.ref_name);
        match self.line {
            Some(l) => format!("{}@{}:{}#L{}", snapshot.repo_id, r, self.path, l),
            None => format!("{}@{}:{}", snapshot.repo_id, r, self.path),
        }
    }
}

/// Index of a [`Module`] within one [`ParseOutput`]. Storage assigns global
/// ids; parsers only ever refer to their own modules.
///
/// [`ParseOutput`]: crate::parser::ParseOutput
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ModuleIdx(pub u32);

/// Why a module exists in the repo, from its path (design §4.3). Only
/// [`ModuleRole::Primary`] modules publish, and `impact()` skips the others
/// by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModuleRole {
    /// A real module of the repo.
    Primary,
    /// Test data: `testdata/`, `fixtures/`, `src/it/`, ...
    Fixture,
    /// A vendored copy of someone else's code: `vendor/`, `third_party/`, ...
    Vendored,
    /// Examples, samples, benchmarks, docs.
    Example,
    /// Build logic: `buildSrc/`, `build-logic/`.
    BuildLogic,
}

/// A buildable unit inside a repo, at a path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Module {
    /// Ecosystem of the coordinates it publishes and consumes.
    pub ecosystem: Ecosystem,
    /// Tool that builds it.
    pub build_system: BuildSystem,
    /// Directory of the module, relative to the root (`""` for the root).
    pub path: String,
    /// The manifest that defines it (e.g. `api/go.mod`).
    pub manifest_path: String,
    /// Declared name, if any (project name, crate name, ...).
    pub name: Option<String>,
    /// Role from the path.
    pub role: ModuleRole,
    /// Enclosing workspace / aggregator module, if any.
    pub parent: Option<ModuleIdx>,
    /// Where the module is declared.
    pub provenance: Provenance,
}

/// How a publication's coordinate was obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Confidence {
    /// Spelled literally in the manifest.
    Exact,
    /// Assembled by convention (Gradle group + project path, inherited Maven
    /// groupId, csproj file stem, ...).
    Inferred,
}

/// A module produces a coordinate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Publication {
    /// The producing module.
    pub module: ModuleIdx,
    /// What it produces.
    pub coordinate: Coordinate,
    /// Declared version, verbatim.
    pub version: Option<String>,
    /// How sure we are.
    pub confidence: Confidence,
    /// Where it is declared.
    pub provenance: Provenance,
}

/// Dependency scope, mapped from each ecosystem's own vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Scope {
    /// Needed to compile and run (`implementation`, `dependencies`, ...).
    Compile,
    /// Needed at run time only.
    Runtime,
    /// Tests only.
    Test,
    /// Development only (`devDependencies`, dependency groups).
    Dev,
    /// Build tooling (plugins, annotation processors, build-dependencies).
    Build,
    /// Optional / extras.
    Optional,
    /// npm peer dependency.
    Peer,
    /// Provided by the environment (`compileOnly`, Maven `provided`).
    Provided,
    /// A BOM imported for version management (Maven `import`, Gradle platform).
    Import,
    /// A Gradle configuration we have no mapping for (custom configurations
    /// such as `osgiVerification`, a declared `configurations.create(...)`).
    /// Not assumed to be compile; `impact` follows it only on request.
    Other,
    /// Build-tool plugins and their own classpath: Maven
    /// `<build><plugins><plugin>` and its `<dependencies>`, Gradle
    /// code-quality tool configurations (`checkstyle`, `pmd`, `spotbugs`,
    /// `jacocoAgent`, ...). Never part of the artifact; `impact` follows it
    /// only on request.
    BuildPlugin,
}

/// Which kind of statement a dependency fact came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DepSource {
    /// A manifest declaration.
    Declared,
    /// A lockfile entry.
    Locked,
    /// A Gradle version catalog entry referenced by a build script.
    VersionCatalog,
    /// A version supplied by `dependencyManagement` / a BOM.
    BomManaged,
    /// NuGet Central Package Management (`Directory.Packages.props`).
    CentralPackage,
    /// Cargo `workspace = true` inheritance.
    WorkspaceInherited,
    /// A Go `require` marked `// indirect`: a transitive requirement the
    /// module does not import itself (a manifest-recorded pin, treated like
    /// a lock-only row).
    Indirect,
    /// A `.gitmodules` entry paired with the tree's gitlink at its `path`:
    /// a direct, exact pin of another repo's commit (not a transitive pin).
    Gitlink,
    /// No file writes it: the .NET SDK, or a project SDK that is a package,
    /// adds it to the project. Its row has the project file and no line.
    Sdk,
    /// The same of the earlier release that the package validation of the .NET
    /// SDK downloads to compare the package of the project with. It is no
    /// reference: nothing is built with it.
    SdkBaseline,
}

/// Whether the source of a stored row is one of those that no file writes.
pub fn is_of_sdk(source: &str) -> bool {
    [DepSource::Sdk, DepSource::SdkBaseline]
        .iter()
        .any(|s| s.as_str() == source)
}

/// [`DepSource::SdkBaseline`] as it is stored.
pub const SDK_BASELINE: &str = "sdk-baseline";

impl DepSource {
    /// A transitive pin rather than a direct declaration: lockfile entries
    /// and Go `// indirect` requirements. With no direct sibling row for
    /// the same (module, coordinate) such a row is `lock_only`.
    pub fn is_pin(self) -> bool {
        matches!(self, DepSource::Locked | DepSource::Indirect)
    }

    /// As it is stored and served.
    pub fn as_str(self) -> &'static str {
        match self {
            DepSource::Declared => "declared",
            DepSource::Locked => "locked",
            DepSource::VersionCatalog => "version-catalog",
            DepSource::BomManaged => "bom-managed",
            DepSource::CentralPackage => "central-package",
            DepSource::WorkspaceInherited => "workspace-inherited",
            DepSource::Indirect => "indirect",
            DepSource::Gitlink => "gitlink",
            DepSource::Sdk => "sdk",
            DepSource::SdkBaseline => SDK_BASELINE,
        }
    }
}

/// A version constraint: the raw text always, a parsed form when we could.
/// Unparsable constraints are kept (with a diagnostic), never dropped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Constraint {
    /// Verbatim, e.g. `^1.6.0`, `[4.12,)`, `>=2.31,<3`, `v0.17.0`.
    pub raw: String,
    /// Whether the ecosystem's range grammar accepted `raw`.
    pub parsed: bool,
}

/// How a dependency edge resolved (design §4.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Resolution {
    /// Not resolved yet (the state parsers emit unless they prove an
    /// intra-repo link).
    Pending,
    /// A module of the same snapshot (path dep, reactor module, workspace
    /// member, `replace => ./dir`).
    InternalResolved {
        /// The target module.
        module: ModuleIdx,
    },
    /// Exactly one primary publication in another repo of the corpus.
    CrossRepo {
        /// The source repo.
        repo_id: String,
        /// Manifest path of the publishing module there.
        manifest_path: String,
    },
    /// Nothing in the corpus publishes the coordinate.
    External,
    /// The coordinate could not be determined statically.
    Unresolved {
        /// Why (e.g. `computed Gradle notation`, `property from external parent`).
        reason: String,
    },
    /// More than one repo publishes the coordinate (forks, copies).
    Ambiguous {
        /// `(repo_id, manifest_path)` candidates, best first.
        candidates: Vec<(String, String)>,
    },
}

/// A module depends on a coordinate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dependency {
    /// The depending module.
    pub module: ModuleIdx,
    /// The normalized target.
    pub coordinate: Coordinate,
    /// The target as spelled in the file. For Python with the extras that a
    /// build requirement asks for (`versioneer[toml]`), normalized, and in a
    /// lockfile with those of them that it has the packages of.
    pub raw_name: String,
    /// Declared constraint, if any.
    pub constraint: Option<Constraint>,
    /// Exact locked version (lockfiles, gitlink commits).
    pub locked_version: Option<String>,
    /// Scope.
    pub scope: Scope,
    /// Kind of statement.
    pub source: DepSource,
    /// Resolution status.
    pub target: Resolution,
    /// Where it is stated.
    pub provenance: Provenance,
    /// Whether the module's published artifact keeps this dependency
    /// (design `serving-incremental.md` §7). `None` for scopes that never
    /// reach a published artifact (test, dev, build, build-plugin, other).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published: Option<Published>,
    /// Whether the module has this dependency at all needs evaluation: a
    /// filter that is not read may leave the module out. No tool takes such a
    /// row for a use.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub use_unknown: bool,
}

/// Whether a published artifact keeps a source-declared dependency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PublishedForm {
    /// The publishing build, read statically, removes or rewrites it.
    Differs,
    /// Not settled statically (anything outside the graph's facts).
    Unchecked,
    /// The whole effective publishing configuration is static and inside
    /// the graph, and nothing in it touches this dependency.
    Confirmed,
}

impl PublishedForm {
    /// Stable lowercase name.
    pub fn as_str(self) -> &'static str {
        match self {
            PublishedForm::Differs => "differs",
            PublishedForm::Unchecked => "unchecked",
            PublishedForm::Confirmed => "confirmed",
        }
    }
}

/// How a `differs` dependency is published.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PublishedHow {
    /// Shaded into the artifact; the code may still be there.
    Bundled,
    /// Removed from the published metadata.
    Dropped,
    /// Published under another scope (e.g. runtime instead of compile).
    Rescoped,
}

impl PublishedHow {
    /// Stable lowercase name.
    pub fn as_str(self) -> &'static str {
        match self {
            PublishedHow::Bundled => "bundled",
            PublishedHow::Dropped => "dropped",
            PublishedHow::Rescoped => "rescoped",
        }
    }
}

/// Short machine reasons for `differs` and `unchecked`.
pub mod published_why {
    /// `maven-shade-plugin` with a dependency-reduced POM.
    pub const SHADE_REDUCED_POM: &str = "shade_reduced_pom";
    /// `flatten-maven-plugin` with `<dependencies>remove</dependencies>`.
    pub const FLATTEN_REMOVES_DEPENDENCIES: &str = "flatten_removes_dependencies";
    /// NuGet `PrivateAssets="all"`.
    pub const PRIVATE_ASSETS_ALL: &str = "private_assets_all";
    /// The Gradle publication is the shadow component.
    pub const GRADLE_SHADOW_COMPONENT: &str = "gradle_shadow_component";
    /// Gradle `implementation` under `java-library` is published at
    /// runtime scope.
    pub const GRADLE_IMPLEMENTATION_RUNTIME: &str = "gradle_implementation_runtime";
    /// Part of the configuration is outside the graph (or outside what the
    /// caller may see): a parent POM not in the corpus, or hidden.
    pub const EXTERNAL_PARENT: &str = "external_parent";
    /// A profile mentions a rewriting plugin or `<dependencies>`.
    pub const PROFILE_GATED: &str = "profile_gated";
    /// Configuration the static reader does not settle (`${...}`,
    /// `pluginManagement`, an unmodelled flatten mode, ...).
    pub const COMPUTED_CONFIG: &str = "computed_config";
    /// A Gradle convention plugin, script plugin or root cross-project block.
    pub const CONVENTION_PLUGIN: &str = "convention_plugin";
    /// A Maven build extension (`<extensions>true</extensions>`, `<build><extensions>`).
    pub const UNMODELLED_BUILD_EXTENSION: &str = "unmodelled_build_extension";
    /// Publish-time metadata is computed (`prepack` scripts, `dynamic`, `setup.py`).
    pub const DYNAMIC_METADATA: &str = "dynamic_metadata";
    /// The module publishes nothing the graph recognizes (non-primary,
    /// `maven.deploy.skip`, Tycho, requirements files, ...).
    pub const NOT_PUBLISHED: &str = "not_published";
    /// A transitive pin (lockfile entry): no published artifact declares it.
    pub const LOCKFILE_PIN: &str = "lockfile_pin";
    /// No rule for this ecosystem or build tool yet, or a v2 graph.
    pub const NOT_COMPUTED: &str = "not_computed";
    /// Gradle `compileOnly`: in neither `apiElements` nor `runtimeElements`
    /// (agent-tools §5.1).
    pub const GRADLE_COMPILE_ONLY: &str = "gradle_compile_only";
    /// Gradle `compileOnlyApi`: what a consumer gets depends on whether it
    /// reads Gradle Module Metadata or the POM (the POM mapping is not
    /// documented).
    pub const CONSUMER_TOOL_DEPENDENT: &str = "consumer_tool_dependent";
    /// Feature variants, Kotlin Multiplatform, Android, test fixtures or
    /// component variant edits: not modelled.
    pub const UNMODELLED_VARIANT: &str = "unmodelled_variant";
    /// NuGet: `compile` does not flow, `runtime` does (agent-tools §5.2).
    pub const PARTIAL_ASSETS: &str = "partial_assets";
    /// NuGet: neither `compile` nor `runtime` flows; other assets (`build`,
    /// `analyzers`, `contentFiles`, `native`) do. A deviation from the
    /// design table, which gave both partial rows one value: exposure is
    /// derived from the verdict, and these two rows differ in exposure.
    pub const NON_CODE_ASSETS: &str = "non_code_assets";
    /// NuGet `SuppressDependenciesWhenPacking=true`.
    pub const SUPPRESSED_DEPENDENCIES: &str = "suppressed_dependencies";
    /// The referenced NuGet package is a development dependency
    /// (`DevelopmentDependency=true` in its project).
    pub const DEVELOPMENT_DEPENDENCY: &str = "development_dependency";
    /// Whether the referenced NuGet package is a development dependency is
    /// not known to the caller (external, no visible publisher, or visible
    /// publishers that disagree).
    pub const PACKAGE_METADATA_UNKNOWN: &str = "package_metadata_unknown";
    /// NuGet package pruning may remove this direct reference (an SDK prune
    /// list, which is not repo content).
    pub const PACKAGE_PRUNING: &str = "package_pruning";

    /// Every value, in declaration order (the closed vocabulary).
    pub const ALL: &[&str] = &[
        SHADE_REDUCED_POM,
        FLATTEN_REMOVES_DEPENDENCIES,
        PRIVATE_ASSETS_ALL,
        GRADLE_SHADOW_COMPONENT,
        GRADLE_IMPLEMENTATION_RUNTIME,
        EXTERNAL_PARENT,
        PROFILE_GATED,
        COMPUTED_CONFIG,
        CONVENTION_PLUGIN,
        UNMODELLED_BUILD_EXTENSION,
        DYNAMIC_METADATA,
        NOT_PUBLISHED,
        LOCKFILE_PIN,
        NOT_COMPUTED,
        GRADLE_COMPILE_ONLY,
        CONSUMER_TOOL_DEPENDENT,
        UNMODELLED_VARIANT,
        PARTIAL_ASSETS,
        NON_CODE_ASSETS,
        SUPPRESSED_DEPENDENCIES,
        DEVELOPMENT_DEPENDENCY,
        PACKAGE_METADATA_UNKNOWN,
        PACKAGE_PRUNING,
    ];
}

/// A fact a [`Published`] verdict used: one file of one snapshot.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct BasisFact {
    /// Repo of the file.
    pub repo_id: String,
    /// Ref of the snapshot.
    pub ref_name: String,
    /// Path of the file.
    pub path: String,
    /// Blob read.
    pub blob_oid: String,
}

/// The published-form verdict of one dependency row (§7.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Published {
    /// confirmed | differs | unchecked.
    pub form: PublishedForm,
    /// Only with `differs`.
    pub how: Option<PublishedHow>,
    /// With `differs` and `unchecked`.
    pub why: Option<String>,
    /// The files of *other* snapshots the verdict read (§7.4): corpus
    /// parent POMs. Files of the row's own snapshot are visible exactly when
    /// the row is and are not listed. At query time a verdict whose basis
    /// the caller cannot fully see reads as `unchecked` / `external_parent`.
    pub basis: Vec<BasisFact>,
    /// NuGet (agent-tools §5.2): the verdict this row has when every
    /// publisher of its target **the caller can see** is a package that is
    /// not a development dependency. The stored verdict is then `unchecked`
    /// / `package_metadata_unknown`; the query layer selects per caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_not_dev: Option<Box<Published>>,
}

impl Published {
    /// `confirmed` on `basis`.
    pub fn confirmed(basis: Vec<BasisFact>) -> Self {
        Published {
            form: PublishedForm::Confirmed,
            how: None,
            why: None,
            basis,
            if_not_dev: None,
        }
    }

    /// `differs` on `basis`.
    pub fn differs(how: PublishedHow, why: &str, basis: Vec<BasisFact>) -> Self {
        Published {
            form: PublishedForm::Differs,
            how: Some(how),
            why: Some(why.to_string()),
            basis,
            if_not_dev: None,
        }
    }

    /// `unchecked` on `basis`.
    pub fn unchecked(why: &str, basis: Vec<BasisFact>) -> Self {
        Published {
            form: PublishedForm::Unchecked,
            how: None,
            why: Some(why.to_string()),
            basis,
            if_not_dev: None,
        }
    }
}

impl Scope {
    /// Whether rows of this scope can appear in a published artifact's
    /// metadata (§7.2): compile, runtime, provided, optional, peer, import.
    pub fn publishable(self) -> bool {
        matches!(
            self,
            Scope::Compile
                | Scope::Runtime
                | Scope::Provided
                | Scope::Optional
                | Scope::Peer
                | Scope::Import
        )
    }
}

/// Severity of a [`Diagnostic`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Severity {
    /// Expected limitation (e.g. a computed expression we never evaluate).
    Info,
    /// Something was dropped or could not be parsed.
    Warn,
}

/// Machine-readable diagnostic codes, so "no deps" and "couldn't tell" differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DiagCode {
    /// The file was larger than its size cap and was not read.
    SizeCap,
    /// A nesting / interpolation / include depth cap was hit.
    DepthCap,
    /// A count cap (files per repo, facts per file) was hit.
    CountCap,
    /// The file is not valid for its format.
    ParseError,
    /// The file, or its path, is not UTF-8.
    NotUtf8,
    /// A construct needs evaluation (Groovy/Kotlin/Python/Starlark) and was skipped.
    UnevaluatedExpression,
    /// A Gradle `libs.*` accessor with no matching catalog entry.
    UnknownCatalogAlias,
    /// A Maven parent outside the repo left values unresolved.
    ExternalParent,
    /// The blob listed in the tree could not be read.
    MissingBlob,
    /// A `.gitmodules` entry with no gitlink at its path, a gitlink with no
    /// `.gitmodules` entry, or an entry git would not use: no edge.
    UnpairedGitlink,
    /// The build was told not to index this file's content, so it was not
    /// read.
    ExcludedByConfig,
    /// A manifest that is a symbolic link. Links are not followed.
    Symlink,
    /// Nothing is missing: a Python project is a member of the uv workspace
    /// whose root is in the folder that the message is. One further up has no
    /// say in it.
    WorkspaceRoot,
    /// Where a package comes from is not known, or not said in full: a local
    /// path without a project, or a place too many. The package has its row,
    /// and no other one is concerned.
    PackagePlace,
}

/// Messages of the [`Severity::Info`] notes on a lockfile no manifest
/// claims, or whose packages none declares: no fact comes from it. [`crate::facts::indirect`]
/// looks for exactly these, so a parser that skips such a file uses one of
/// them.
pub mod unclaimed_lock {
    /// npm, yarn, pnpm (e.g. Kotlin/JS `kotlin-js-store/yarn.lock`).
    pub const NPM: &str = "lockfile has no package.json in its directory or workspace; its direct \
                           dependencies are unknown, so no facts were taken from it";
    /// npm, yarn, pnpm: a `package.json` claims it, and none declares a
    /// dependency.
    pub const NPM_UNDECLARED: &str = "lockfile lists packages, but no package.json read with it \
                                      declares a dependency; no facts were taken from it";
    /// `Cargo.lock`.
    pub const CARGO: &str = "no Cargo package or workspace at this lockfile's directory";
    /// `gradle.lockfile`.
    pub const GRADLE: &str = "lockfile outside any Gradle project";
    /// Every one of them.
    pub const ALL: [&str; 4] = [NPM, NPM_UNDECLARED, CARGO, GRADLE];
}

/// The [`Severity::Warn`] note on a `uv.lock`, a `poetry.lock` or a
/// `packages.lock.json` in a format of a version that is not known: it is not
/// read. [`crate::facts::eco`] looks for [`PREFIX`](unknown_lock::PREFIX).
pub mod unknown_lock {
    /// How the note starts.
    pub const PREFIX: &str = "lockfile in a format that is not known, not read: version ";
    /// Most characters of a version in a note.
    const MAX: usize = 32;

    /// The note on `version`; empty: the file gives none.
    pub fn note(version: &str) -> String {
        if version.is_empty() {
            return format!("{PREFIX}not given");
        }
        let short: String = version.chars().take(MAX).collect();
        format!("{PREFIX}{short:?}")
    }
}

/// Messages of the [`DiagCode::UnevaluatedExpression`] notes on a manifest
/// that may declare a dependency which has no row, because the declaration
/// is made elsewhere or by code. [`crate::facts::manifests`] looks for
/// [`PREFIX`](not_in_full::PREFIX). The texts are fixed: they carry nothing
/// of the file.
pub mod not_in_full {
    /// How each of them starts.
    pub const PREFIX: &str = "not read in full: ";
    /// Gradle: `dependencies.add(...)`, a helper, a plugin class.
    pub const CODE: &str = "not read in full: code of the build may add dependencies";
    /// Gradle: `apply from:`.
    pub const APPLIED: &str =
        "not read in full: it applies a script that declares dependencies or was not read";
    /// Gradle: an alias that no catalog has, or a computed plugin id.
    pub const PLUGIN: &str = "not read in full: it applies a plugin whose id is not known";
    /// Gradle: a settings script that gives a project another build file.
    pub const BUILD_FILE: &str = "not read in full: it names a build file that is not read as one";
    /// MSBuild: an import of a file this reader does not look at.
    pub const IMPORT: &str = "not read in full: it imports a file that is not read";
    /// MSBuild: a `Directory.Build.rsp` that can set a property.
    pub const OPTIONS: &str =
        "not read in full: a Directory.Build.rsp can give it properties that are not read";
    /// MSBuild: a note on a file that the project imports, for the project.
    pub const IMPORTED: &str = "not read in full: it imports a file that is not read in full";
    /// MSBuild: a package that the SDK adds, or a project SDK that is a package.
    pub const OF_SDK: &str =
        "not read in full: its SDK adds packages whose names are not known here";
    /// MSBuild, npm: there was more to work out than the reader does.
    pub const WORK: &str = "not read in full: it takes too much work to evaluate";
    /// A workspace member or a Maven module without a manifest at its place.
    pub const MEMBER: &str = "not read in full: it names a member that is not in this snapshot";
    /// A workspace with more patterns than are compared, or with one that is
    /// written in a way this reader does not know.
    pub const MEMBERS: &str = "not read in full: it names members in a way that is not read";
    /// A workspace member that is a symbolic link.
    pub const LINK: &str = "not read in full: a member is a symbolic link; not followed";
    /// Maven: an entity of the POM that may stand for a declaration.
    pub const ENTITY: &str = "not read in full: it uses an XML entity, which is not expanded";
    /// A section that is not read, or is written in a way that is not.
    pub const SECTION: &str =
        "not read in full: it declares dependencies in a place that is not read";
    /// uv, Poetry: a requirement of which not every source is kept
    /// ([`DiagCode::PackagePlace`](super::DiagCode::PackagePlace)).
    pub const SOURCES: &str = "not read in full: it takes packages from more places than are kept";
    /// npm, yarn, pnpm: `catalog:` for a package that no catalog here has.
    pub const CATALOG: &str = "not read in full: it names a catalog entry that is not here";
    /// npm, yarn, pnpm, bun: an entry of a catalog, or a specifier, that can
    /// stand for another package than its name says.
    pub const ENTRY: &str = "not read in full: it uses an entry whose package is not certain";
    /// npm, yarn, pnpm: an override that puts another package in the place of
    /// one.
    pub const ELSEWHERE: &str = "not read in full: it gives a package of others another dependency";
    /// pnpm: a `.pnpmfile.cjs`, or a setting that names such a file or a plugin.
    pub const HOOKS: &str = "not read in full: a hook of pnpm may change its dependencies";
    /// A lockfile that records a workspace member the tree does not have.
    pub const LOCKED_MEMBER: &str =
        "not read in full: it records a member that is not in this snapshot";
}

/// The [`DiagCode::UnevaluatedExpression`] note on a project that publishes
/// under a name only the build knows, so that the name in the graph is none
/// or a guess. [`crate::facts::manifests`] looks for
/// [`PREFIX`](computed_name::PREFIX) and reads the name after it.
pub mod computed_name {
    /// How the note starts.
    pub const PREFIX: &str = "published name not known: ";
    /// What stands for a part of the name that is not known.
    pub const ANY: &str = "*";
    /// Most bytes of a name in a note; a longer one is not known at all.
    const MAX: usize = 512;

    /// The note on `name`, with [`ANY`] for what is not known of it.
    pub fn note(name: &str) -> String {
        let name = if name.len() > MAX { ANY } else { name };
        format!("{PREFIX}{name}")
    }
}

/// The note on a project of which it is not known whether it is published.
pub mod publish_unknown {
    /// How the note starts.
    pub const PREFIX: &str = "whether published not known: ";

    /// The note on the project `path`.
    pub fn note(path: &str) -> String {
        format!("{PREFIX}a filter of the projects decides it for {path}")
    }

    /// The same where it is a condition in the script.
    pub fn by_condition(path: &str) -> String {
        format!("{PREFIX}a condition decides it for {path}")
    }

    /// The same where the project has a plugin that publishes, and nothing that
    /// is read says what.
    pub fn undeclared(path: &str) -> String {
        format!("{PREFIX}no script that is read declares a publication of {path}")
    }
}

/// A note about a file the graph could not fully understand.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Diagnostic {
    /// Where.
    pub provenance: Provenance,
    /// How bad.
    pub severity: Severity,
    /// What kind.
    pub code: DiagCode,
    /// Human-readable detail.
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_names_are_rejected_per_ecosystem() {
        use Ecosystem::*;
        for (e, n) in [
            (Maven, "org.junit:junit"),
            (Maven, "io.ktor:ktor-client-core"),
            (Npm, "@vue/shared"),
            (Npm, "lodash.merge"),
            (Go, "golang.org/x/text"),
            (Go, "gopkg.in/yaml.v3"),
            (Go, "github.com/a/b/v2"),
            (Cargo, "serde-json"),
            (Pypi, "zope-interface"),
            (Nuget, "newtonsoft.json"),
        ] {
            assert_eq!(name_error(e, n), None, "{e} {n}");
        }
        for (e, n) in [
            (Maven, ":"),
            (Maven, "a:b:c"),
            (Maven, "&g;:x"),
            (Maven, "org.sys:&ext;"),
            (Maven, "${grp:x"),
            (Npm, ""),
            (Npm, "a b"),
            (Npm, "@scope"),
            (Go, "("),
            (Go, ";"),
            (Go, "a//b"),
            (Cargo, "a.b"),
            (Pypi, "-x"),
            (Pypi, "evil @ file:///etc/passwd"),
            (Nuget, ""),
            (Nuget, "a/b"),
        ] {
            assert!(name_error(e, n).is_some(), "{e} {n:?}");
        }
    }

    #[test]
    fn normalizes_names_per_ecosystem() {
        let n = |e, s| normalize_name(e, s);
        assert_eq!(
            n(Ecosystem::Pypi, "Flask_SQLAlchemy..ext"),
            "flask-sqlalchemy-ext"
        );
        assert_eq!(n(Ecosystem::Pypi, "requests"), "requests");
        assert_eq!(n(Ecosystem::Cargo, "Serde_JSON"), "serde-json");
        assert_eq!(n(Ecosystem::Nuget, "Newtonsoft.Json"), "newtonsoft.json");
        assert_eq!(
            n(Ecosystem::Npm, "@Vue/Compiler-Core"),
            "@vue/compiler-core"
        );
        assert_eq!(
            n(Ecosystem::Go, " github.com/Foo/bar/v2 "),
            "github.com/Foo/bar/v2"
        );
        assert_eq!(
            n(Ecosystem::Maven, "com.squareup.okhttp3:okhttp"),
            "com.squareup.okhttp3:okhttp"
        );
    }

    #[test]
    fn canonical_git_urls_match_across_spellings() {
        let want = "github.com/google/googletest";
        for u in [
            "https://github.com/google/googletest.git",
            "https://GitHub.com/google/googletest/",
            "git@github.com:google/googletest.git",
            "ssh://git@github.com/google/googletest",
            "github.com/google/googletest",
            "https://github.com:443/google/googletest.git",
        ] {
            assert_eq!(canonical_git_url(u), want, "{u}");
        }
        assert_eq!(canonical_git_url(""), "");
    }

    #[test]
    fn ecosystem_round_trips_through_str() {
        for e in Ecosystem::ALL {
            assert_eq!(e.as_str().parse::<Ecosystem>(), Ok(e));
        }
        assert!("gradle".parse::<Ecosystem>().is_err());
    }

    #[test]
    fn provenance_cites_short_branch_names() {
        let snap = SnapshotId {
            repo_id: "github.com/x/y".into(),
            ref_name: "refs/heads/main".into(),
            commit: "c".into(),
        };
        let p = Provenance {
            path: "go.mod".into(),
            line: Some(3),
            blob_oid: "b".into(),
        };
        assert_eq!(p.cite(&snap), "github.com/x/y@main:go.mod#L3");
        let p = Provenance { line: None, ..p };
        assert_eq!(p.cite(&snap), "github.com/x/y@main:go.mod");
    }
}
