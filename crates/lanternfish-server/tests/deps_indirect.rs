//! Indirect packages the dependency graph does not hold are disclosed.
//!
//! The npm and Cargo parsers keep a lockfile's direct dependencies only,
//! and with no lockfile the indirect set is not in the source at all. An
//! answer that was asked to count indirect packages then says so: one
//! `indirect_not_read` entry in `skipped[]` with `complete: false`, from
//! `lf_deps_dependents` and `lf_deps_dependencies` (`include_transitive`),
//! `lf_deps_resolved_versions` and `lf_deps_build_facts`
//! (`include_lock_only`).
//!
//! One small repository per case, so every rule is read alone, by a
//! caller who sees that repository only. The hidden-equals-absent tests
//! compare a restricted caller on the full graph with the same calls on a
//! graph built from what that caller sees.

#[path = "support/fixture_dir.rs"]
mod fixture_dir;

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};

use fixture_dir::fixture_dir;
use lanternfish_core::{Engine, HashAlgo, Manifest, RefEntry, RepoEntry};
use lanternfish_deps::{EcosystemParser, ExtractCache, Limits};
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::CancelToken;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::deps::DepsDb;
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::{AllVisible, RefSetVisibility, Visibility};
use serde_json::{Value, json};

/// `(path, content)`. [`BAD`] in either stands for a byte that is not
/// UTF-8, and a content that starts with [`LINK`] is a symlink's target.
type Files = &'static [(&'static str, &'static str)];
const BAD: char = '\u{F8FF}';
const LINK: &str = "link:";

const NPM_PKG: &str = r#"{"name": "app", "version": "1.0.0", "dependencies": {"left": "^1.0.0"}}"#;
const NPM_LOCK: &str = r#"{
  "name": "app", "version": "1.0.0", "lockfileVersion": 3,
  "packages": {
    "": {"name": "app", "version": "1.0.0", "dependencies": {"left": "^1.0.0"}},
    "node_modules/left": {"version": "1.0.0", "dependencies": {"deep": "^4.0.0"}},
    "node_modules/deep": {"version": "4.17.0"}
  }
}
"#;
const NPM_LOCK_V4: &str = r#"{
  "name": "app", "lockfileVersion": 4,
  "graph": [["left", "1.0.0", ["deep"]], ["deep", "4.17.0", []]]
}
"#;
const PNPM_LOCK_V13: &str = "lockfileVersion: '13.0'\n\nprojects: {\n  \".\": {dependencies: {left: {specifier: ^1.0.0, version: 1.0.0}}},\n}\n\npackages: {\n  \"left@1.0.0\": {dependencies: {deep: 4.17.0}},\n  \"deep@4.17.0\": {},\n}\n";
const YARN_LOCK: &str = "# yarn lockfile v1\n\n\nleft@^1.0.0:\n  version \"1.0.0\"\n  dependencies:\n    deep \"^4.0.0\"\n\ndeep@^4.0.0:\n  version \"4.17.0\"\n";
const PNPM_LOCK: &str = "lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    dependencies:\n      left:\n        specifier: ^1.0.0\n        version: 1.0.0\n\npackages:\n\n  deep@4.17.0:\n    resolution: {integrity: sha512-x}\n\n  left@1.0.0:\n    resolution: {integrity: sha512-y}\n\nsnapshots:\n\n  deep@4.17.0: {}\n\n  left@1.0.0:\n    dependencies:\n      deep: 4.17.0\n";
const CARGO_TOML: &str =
    "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nleft = \"1\"\n";
const CARGO_LOCK: &str = r#"version = 3

[[package]]
name = "app"
version = "0.1.0"
dependencies = [
 "left",
]

[[package]]
name = "deep"
version = "4.17.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "left"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
dependencies = [
 "deep",
]
"#;
const GO_MOD: &str = "module example.com/app\n\ngo 1.21\n\nrequire example.com/left v1.0.0\n\nrequire example.com/deep v4.17.0 // indirect\n";
const GO_MOD_OLD: &str = "module example.com/app\n\ngo 1.16\n\nrequire example.com/left v1.0.0\n";
const PYPROJECT: &str =
    "[project]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"left>=1\"]\n";
/// What `hatchling` needs is in no lockfile that does not list it.
const PYPROJECT_BUILT: &str = "[build-system]\nrequires = [\"hatchling\"]\nbuild-backend = \"hatchling.build\"\n\n[project]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"left>=1\"]\n";
const UV_LOCK_HATCHLING: &str = r#"version = 1

[[package]]
name = "deep"
version = "4.17.0"
source = { registry = "https://pypi.org/simple" }

[[package]]
name = "hatchling"
version = "1.27.0"
source = { registry = "https://pypi.org/simple" }

[[package]]
name = "left"
version = "1.0.0"
source = { registry = "https://pypi.org/simple" }
"#;
const UV_LOCK_NEW: &str = "version = 2\n\n[[package]]\nname = \"left\"\nversion = \"1.0.0\"\n";
const POETRY_LOCK_NEW: &str =
    "[[package]]\nname = \"left\"\nversion = \"1.0.0\"\n\n[metadata]\nlock-version = \"3.0\"\n";
const NUGET_LOCK_NEW: &str = r#"{"version": 3, "net8.0": {"framework": "net8.0", "dependencies": {"Left": {"type": "Direct", "resolved": "1.0.0"}}}}"#;
const UV_LOCK: &str = r#"version = 1
requires-python = ">=3.9"

[[package]]
name = "app"
version = "0.1.0"
source = { editable = "." }
dependencies = [
    { name = "left" },
]

[[package]]
name = "deep"
version = "4.17.0"
source = { registry = "https://pypi.org/simple" }

[[package]]
name = "left"
version = "1.0.0"
source = { registry = "https://pypi.org/simple" }
dependencies = [
    { name = "deep" },
]
"#;
const POETRY_PROJECT: &str = "[tool.poetry]\nname = \"app\"\nversion = \"0.1.0\"\n\n[tool.poetry.dependencies]\npython = \"^3.9\"\nleft = \"^1.0\"\n";
const POETRY_LOCK: &str = r#"[[package]]
name = "deep"
version = "4.17.0"
description = ""
optional = false
python-versions = "*"

[[package]]
name = "left"
version = "1.0.0"
description = ""
optional = false
python-versions = "*"

[package.dependencies]
deep = ">=4"
"#;
const POETRY_LOCK_CUT: &str =
    "[[package]]\nname = \"left\"\nversion = \"1.0.0\"\n\n[[package]]\nname = \"de";
const SETUP_COMPUTED: &str = "from setuptools import setup\nsetup(name=\"app\", install_requires=open(\"r\").read().split())\n";
const COMPILED: &str = "#\n# This file is autogenerated by pip-compile with Python 3.11\n# by the following command:\n#\n#    pip-compile requirements.in\n#\ndeep==4.17.0\n    # via left\nleft==1.0.0\n    # via -r requirements.in\n";
const CSPROJ: &str = r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup>
  <ItemGroup><PackageReference Include="Left" Version="1.0.0" /></ItemGroup>
</Project>
"#;
const CSPROJ_OLD: &str = r#"<Project ToolsVersion="15.0">
  <PropertyGroup><AssemblyName>App</AssemblyName></PropertyGroup>
</Project>
"#;
const NUGET_LOCK: &str = r#"{
  "version": 1,
  "dependencies": {
    "net8.0": {
      "Left": {"type": "Direct", "requested": "[1.0.0, )", "resolved": "1.0.0", "contentHash": "x", "dependencies": {"Deep": "4.17.0"}},
      "Deep": {"type": "Transitive", "resolved": "4.17.0", "contentHash": "y"}
    }
  }
}
"#;
const PACKAGES_CONFIG: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<packages>
  <package id="Deep" version="4.17.0" targetFramework="net48" />
  <package id="Left" version="1.0.0" targetFramework="net48" />
</packages>
"#;
const POM: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.ex</groupId>
  <artifactId>app</artifactId>
  <version>1.0</version>
  <dependencies>
    <dependency><groupId>org.ex</groupId><artifactId>left</artifactId><version>1.0</version></dependency>
  </dependencies>
</project>
"#;
const GRADLE: &str =
    "plugins { id 'java' }\n\ndependencies {\n    implementation 'org.ex:left:1.0'\n}\n";
const GRADLE_LOCKED: &str = "plugins { id 'java' }\n\ndependencyLocking { lockAllConfigurations() }\n\ndependencies {\n    implementation 'org.ex:left:1.0'\n}\n";
const GRADLE_PART: &str = "plugins { id 'java' }\n\nconfigurations { compileClasspath { resolutionStrategy.activateDependencyLocking() } }\n// dependencyLocking\n\ndependencies {\n    implementation 'org.ex:left:1.0'\n    testImplementation 'org.ex:tool:1.0'\n}\n";
const GRADLE_LOCK: &str = "# This is a Gradle generated file for dependency locking.\norg.ex:deep:4.17.0=compileClasspath,runtimeClasspath\norg.ex:left:1.0=compileClasspath,runtimeClasspath\nempty=annotationProcessor\n";
const SETTINGS: &str = "rootProject.name = 'app'\n";
const GO_MOD_CUT: &str = "module example.com/app\n\ngo 1.21\n\nrequire example.com/left v1.0.0\n\nrequire example.com/deep v4.17.0 // indirect\n\nrequire (((\n";
const PIP_EDITED: &str = "# This file is autogenerated by pip-compile with Python 3.11\nleft==1.0.0\n    # via tool\ntool>=2\n";
const PIP_COMMENT: &str = "# via the internal mirror\nleft==1.0.0\n";
const PIP_SECTIONS: &str = "# direct\nleft>=1\n# dependencies\ntool==1.0\n";
const PIP_ANNOTATED: &str = "deep==4.17.0\n    # via left\nleft==1.0.0  # via -r requirements.in\n";
const PIP_CUT: &str =
    "deep==4.17.0\n    # via left\nleft==1.0.0\n    # via -r requirements.in\n!!!\n";
const CSPROJ_TWO: &str = r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup>
  <ItemGroup>
    <PackageReference Include="Left" Version="1.0.0" />
    <PackageReference Include="Other" Version="1.0.0" />
  </ItemGroup>
</Project>
"#;
const CSPROJ_REF: &str = r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup>
  <ItemGroup>
    <PackageReference Include="Left" Version="1.0.0" />
    <ProjectReference Include="../Lib/Lib.csproj" />
  </ItemGroup>
</Project>
"#;
const CSPROJ_BROKEN: &str = "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n";
const UV_ROOT: &str = "[project]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"left>=1\", \"member\"]\n\n[tool.uv.sources]\nmember = { workspace = true }\n\n[tool.uv.workspace]\nmembers = [\"member\"]\n";
const UV_MEMBER: &str =
    "[project]\nname = \"member\"\nversion = \"0.1.0\"\ndependencies = [\"left>=1\"]\n";
/// The uv.lock of [`UV_MEMBER`] alone.
const UV_LOCK_MEMBER: &str = r#"version = 1

[[package]]
name = "deep"
version = "4.17.0"
source = { registry = "https://pypi.org/simple" }

[[package]]
name = "left"
version = "1.0.0"
source = { registry = "https://pypi.org/simple" }
dependencies = [
    { name = "deep" },
]

[[package]]
name = "member"
version = "0.1.0"
source = { editable = "." }
dependencies = [
    { name = "left" },
]
"#;
const UV_LOCK_WORKSPACE: &str = r#"version = 1

[[package]]
name = "app"
version = "0.1.0"
source = { editable = "." }
dependencies = [
    { name = "left" },
    { name = "member" },
]

[[package]]
name = "deep"
version = "4.17.0"
source = { registry = "https://pypi.org/simple" }

[[package]]
name = "left"
version = "1.0.0"
source = { registry = "https://pypi.org/simple" }
dependencies = [
    { name = "deep" },
]

[[package]]
name = "member"
version = "0.1.0"
source = { editable = "member" }
dependencies = [
    { name = "left" },
]
"#;

/// What an answer about a repository's ecosystem must say.
#[derive(Debug, Clone, Copy)]
enum Want {
    /// Every indirect package is stored: `complete: true`, the `deep` row
    /// is listed.
    Read,
    /// The caller's modules have nothing indirect to miss.
    Nothing,
    /// `modules` counted, `locked` of them with a lockfile not read in
    /// full.
    Unread { modules: u64, locked: u64 },
    /// `n` modules with a lockfile or compiled file that may not list
    /// every package, and nothing else.
    Partial(u64),
    /// `n` places with a dependency file no module came from, and nothing
    /// else.
    Unclaimed(u64),
    /// The `deep` row is listed, and what these build requirements pull in is
    /// not known.
    Built(&'static str),
}
use Want::{Built, Nothing, Partial, Read, Unclaimed, Unread};

impl Want {
    fn gap(self) -> Gap {
        match self {
            Read | Nothing | Built(_) => Gap::default(),
            Unread { modules, locked } => Gap {
                locked,
                none: modules - locked,
                ..Gap::default()
            },
            Partial(partial) => Gap {
                partial,
                ..Gap::default()
            },
            Unclaimed(unclaimed) => Gap {
                unclaimed,
                ..Gap::default()
            },
        }
    }
}

/// What one `indirect_not_read` entry counts, by why.
#[derive(Debug, Clone, Copy, Default)]
struct Gap {
    locked: u64,
    none: u64,
    partial: u64,
    unclaimed: u64,
}

/// A repository whose only manifest is a link.
macro_rules! link {
    ($repo:literal, $c:literal, $file:literal) => {
        (
            $repo,
            $c,
            &[($file, concat!("link:../secret-target/", $file))],
            Unclaimed(1),
        )
    };
}
/// A repository whose only manifest is in a folder whose name is not UTF-8.
macro_rules! odd_path {
    ($repo:literal, $c:literal, $file:literal, $text:expr) => {
        (
            $repo,
            $c,
            &[(concat!("a\u{F8FF}/", $file), $text)],
            Unclaimed(1),
        )
    };
}
/// A repository whose only manifest has content that is not UTF-8.
macro_rules! odd_bytes {
    ($repo:literal, $c:literal, $file:literal, $text:literal) => {
        (
            $repo,
            $c,
            &[($file, concat!($text, "\u{F8FF}\n"))],
            Unclaimed(1),
        )
    };
}

/// `(repo, coordinate of the indirect package, files, want)`.
const CASES: &[(&str, &str, Files, Want)] = &[
    (
        "n/npm",
        "npm:deep",
        &[("package.json", NPM_PKG), ("package-lock.json", NPM_LOCK)],
        Unread {
            modules: 1,
            locked: 1,
        },
    ),
    (
        "n/yarn",
        "npm:deep",
        &[("package.json", NPM_PKG), ("yarn.lock", YARN_LOCK)],
        Unread {
            modules: 1,
            locked: 1,
        },
    ),
    (
        "n/pnpm",
        "npm:deep",
        &[("package.json", NPM_PKG), ("pnpm-lock.yaml", PNPM_LOCK)],
        Unread {
            modules: 1,
            locked: 1,
        },
    ),
    (
        "n/bun",
        "npm:deep",
        &[("package.json", NPM_PKG), ("bun.lock", "{}\n")],
        Unread {
            modules: 1,
            locked: 1,
        },
    ),
    // Lockfile versions the parsers do not know (made up).
    (
        "n/npm-v4",
        "npm:deep",
        &[
            ("package.json", NPM_PKG),
            ("package-lock.json", NPM_LOCK_V4),
        ],
        Unread {
            modules: 1,
            locked: 1,
        },
    ),
    (
        "n/pnpm-v13",
        "npm:deep",
        &[("package.json", NPM_PKG), ("pnpm-lock.yaml", PNPM_LOCK_V13)],
        Unread {
            modules: 1,
            locked: 1,
        },
    ),
    (
        "n/npm-nolock",
        "npm:deep",
        &[("package.json", NPM_PKG)],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    (
        "n/npm-empty",
        "npm:deep",
        &[("package.json", r#"{"name": "app", "version": "1.0.0"}"#)],
        Nothing,
    ),
    (
        "n/cargo",
        "cargo:deep",
        &[("Cargo.toml", CARGO_TOML), ("Cargo.lock", CARGO_LOCK)],
        Unread {
            modules: 1,
            locked: 1,
        },
    ),
    (
        "n/cargo-nolock",
        "cargo:deep",
        &[("Cargo.toml", CARGO_TOML)],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    ("n/go", "go:example.com/deep", &[("go.mod", GO_MOD)], Read),
    (
        "n/go-old",
        "go:example.com/deep",
        &[("go.mod", GO_MOD_OLD)],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    (
        "n/go-none",
        "go:example.com/deep",
        &[("go.mod", "module example.com/app\n\ngo 1.21\n")],
        Nothing,
    ),
    (
        "n/go-work",
        "go:example.com/deep",
        &[("go.work", "go 1.21\n\nuse ./a\n"), ("a/go.mod", GO_MOD)],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    (
        "n/uv",
        "pypi:deep",
        &[("pyproject.toml", PYPROJECT), ("uv.lock", UV_LOCK)],
        Read,
    ),
    // A lockfile does not record what the build requirements pull in, unless
    // it lists them for another reason.
    (
        "n/uv-build",
        "pypi:deep",
        &[("pyproject.toml", PYPROJECT_BUILT), ("uv.lock", UV_LOCK)],
        Built("hatchling"),
    ),
    (
        "n/uv-build-listed",
        "pypi:deep",
        &[
            ("pyproject.toml", PYPROJECT_BUILT),
            ("uv.lock", UV_LOCK_HATCHLING),
        ],
        Read,
    ),
    // Formats of a version that is not known.
    (
        "n/uv-new",
        "pypi:deep",
        &[("pyproject.toml", PYPROJECT), ("uv.lock", UV_LOCK_NEW)],
        Unread {
            modules: 1,
            locked: 1,
        },
    ),
    (
        "n/poetry-new",
        "pypi:deep",
        &[
            ("pyproject.toml", POETRY_PROJECT),
            ("poetry.lock", POETRY_LOCK_NEW),
        ],
        Unread {
            modules: 1,
            locked: 1,
        },
    ),
    (
        "n/nuget-new",
        "nuget:deep",
        &[
            ("App.csproj", CSPROJ),
            ("packages.lock.json", NUGET_LOCK_NEW),
        ],
        Unread {
            modules: 1,
            locked: 1,
        },
    ),
    (
        "n/pipfile",
        "pypi:deep",
        &[
            ("Pipfile", "[packages]\nleft = \"*\"\n"),
            ("Pipfile.lock", "{}"),
        ],
        Unclaimed(1),
    ),
    (
        "n/poetry",
        "pypi:deep",
        &[
            ("pyproject.toml", POETRY_PROJECT),
            ("poetry.lock", POETRY_LOCK),
        ],
        Read,
    ),
    (
        "n/poetry-cut",
        "pypi:deep",
        &[
            ("pyproject.toml", POETRY_PROJECT),
            ("poetry.lock", POETRY_LOCK_CUT),
        ],
        Unread {
            modules: 1,
            locked: 1,
        },
    ),
    (
        "n/pip-compiled",
        "pypi:deep",
        &[("requirements.txt", COMPILED)],
        Read,
    ),
    (
        "n/pip-plain",
        "pypi:deep",
        &[("requirements.txt", "left==1.0.0\n")],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    (
        "n/py-mixed",
        "pypi:deep",
        &[
            ("pyproject.toml", PYPROJECT),
            ("uv.lock", UV_LOCK),
            ("requirements-dev.txt", "tool>=1\n"),
        ],
        Partial(1),
    ),
    (
        "n/py-nolock",
        "pypi:deep",
        &[("pyproject.toml", PYPROJECT)],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    (
        "n/pdm",
        "pypi:deep",
        &[("pyproject.toml", PYPROJECT), ("pdm.lock", "")],
        Unread {
            modules: 1,
            locked: 1,
        },
    ),
    (
        "n/setup-computed",
        "pypi:deep",
        &[(
            "setup.py",
            "from setuptools import setup\nsetup(name=\"app\", install_requires=open(\"r\").read().split())\n",
        )],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    // The build requirement has a row; what setup.py computes has none.
    (
        "n/setup-build",
        "pypi:deep",
        &[
            (
                "pyproject.toml",
                "[build-system]\nrequires = [\"setuptools\"]\n",
            ),
            ("setup.py", SETUP_COMPUTED),
        ],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    (
        "n/setup-compiled",
        "pypi:deep",
        &[("setup.py", SETUP_COMPUTED), ("requirements.txt", COMPILED)],
        Partial(1),
    ),
    (
        "n/py-dynamic",
        "pypi:deep",
        &[(
            "pyproject.toml",
            "[build-system]\nrequires = [\"setuptools\"]\n\n[project]\nname = \"app\"\ndynamic = [\"dependencies\"]\n",
        )],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    (
        "n/nuget",
        "nuget:deep",
        &[("App.csproj", CSPROJ), ("packages.lock.json", NUGET_LOCK)],
        Read,
    ),
    (
        "n/nuget-config",
        "nuget:deep",
        &[
            ("App.csproj", CSPROJ_OLD),
            ("packages.config", PACKAGES_CONFIG),
        ],
        Read,
    ),
    (
        "n/nuget-nolock",
        "nuget:deep",
        &[("App.csproj", CSPROJ)],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    (
        "n/maven",
        "maven:org.ex:deep",
        &[("pom.xml", POM)],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    (
        "n/gradle",
        "maven:org.ex:deep",
        &[("settings.gradle", SETTINGS), ("build.gradle", GRADLE)],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    (
        "n/gradle-locked",
        "maven:org.ex:deep",
        &[
            ("settings.gradle", SETTINGS),
            ("build.gradle", GRADLE_LOCKED),
            ("gradle.lockfile", GRADLE_LOCK),
        ],
        Read,
    ),
    (
        "n/gradle-part",
        "maven:org.ex:deep",
        &[
            ("settings.gradle", SETTINGS),
            ("build.gradle", GRADLE_PART),
            ("gradle.lockfile", GRADLE_LOCK),
        ],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    // Two ecosystems, an example module and a workspace.
    (
        "n/multi",
        "npm:deep",
        &[
            ("package.json", NPM_PKG),
            ("package-lock.json", NPM_LOCK),
            (
                "web/package.json",
                r#"{"name": "web", "dependencies": {"left": "^1.0.0"}}"#,
            ),
            (
                "examples/x/package.json",
                r#"{"name": "x", "dependencies": {"left": "^1.0.0"}}"#,
            ),
            ("Cargo.toml", CARGO_TOML),
            ("Cargo.lock", CARGO_LOCK),
            ("go/go.mod", GO_MOD),
        ],
        Unread {
            modules: 2,
            locked: 1,
        },
    ),
    // Lockfiles no manifest claims, and manifests that do not parse.
    (
        "u/npm-lone",
        "npm:deep",
        &[("package-lock.json", NPM_LOCK)],
        Unclaimed(1),
    ),
    (
        "u/kotlin-js",
        "npm:deep",
        &[
            ("settings.gradle", SETTINGS),
            ("build.gradle", GRADLE_LOCKED),
            ("gradle.lockfile", GRADLE_LOCK),
            ("kotlin-js-store/yarn.lock", YARN_LOCK),
        ],
        Unclaimed(1),
    ),
    (
        "u/npm-empty",
        "npm:deep",
        &[
            ("package.json", r#"{"name": "app", "version": "1.0.0"}"#),
            ("kotlin-js-store/yarn.lock", YARN_LOCK),
        ],
        Unclaimed(1),
    ),
    (
        "u/npm-broken",
        "npm:deep",
        &[("package.json", "{\n"), ("package-lock.json", NPM_LOCK)],
        Unclaimed(1),
    ),
    (
        "u/cargo-lone",
        "cargo:deep",
        &[("Cargo.lock", CARGO_LOCK)],
        Unclaimed(1),
    ),
    (
        "u/cargo-broken",
        "cargo:deep",
        &[("Cargo.toml", "[package\n"), ("Cargo.lock", CARGO_LOCK)],
        Unclaimed(1),
    ),
    // The workspace is a module; no package of it claims the lockfile.
    (
        "u/cargo-virtual",
        "cargo:deep",
        &[
            ("Cargo.toml", "[workspace]\nmembers = [\"gone\"]\n"),
            ("Cargo.lock", CARGO_LOCK),
        ],
        Unread {
            modules: 1,
            locked: 1,
        },
    ),
    (
        "u/pom-broken",
        "maven:org.ex:deep",
        &[("pom.xml", "<project>\n  <dependencies>\n")],
        Unclaimed(1),
    ),
    (
        "u/gradle-lone",
        "maven:org.ex:deep",
        &[("locks/gradle.lockfile", GRADLE_LOCK)],
        Unclaimed(1),
    ),
    (
        "u/csproj-broken",
        "nuget:deep",
        &[("App.csproj", CSPROJ_BROKEN)],
        Unclaimed(1),
    ),
    (
        "u/nuget-one-broken",
        "nuget:deep",
        &[
            ("A/App.csproj", CSPROJ),
            ("A/packages.lock.json", NUGET_LOCK),
            ("B/B.csproj", CSPROJ_BROKEN),
        ],
        Unclaimed(1),
    ),
    // The same, in one folder: the good project's lockfile is not B's.
    (
        "u/nuget-same-folder",
        "nuget:deep",
        &[
            ("App.csproj", CSPROJ),
            ("B.csproj", CSPROJ_BROKEN),
            ("packages.lock.json", NUGET_LOCK),
        ],
        Unclaimed(1),
    ),
    (
        "u/nuget-props-broken",
        "nuget:deep",
        &[
            ("src/App.csproj", CSPROJ),
            ("src/packages.lock.json", NUGET_LOCK),
            ("Directory.Build.props", CSPROJ_BROKEN),
        ],
        Unclaimed(1),
    ),
    (
        "m/setup-kwargs",
        "pypi:deep",
        &[(
            "setup.py",
            "from setuptools import setup\nkw = dict(install_requires=['left'])\nsetup(name=\"app\", version=\"1\", **kw)\n",
        )],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    (
        "m/setup-kwargs-compiled",
        "pypi:deep",
        &[
            (
                "setup.py",
                "from setuptools import setup\nsetup(name=\"app\", **kw)\n",
            ),
            ("requirements.txt", COMPILED),
        ],
        Partial(1),
    ),
    // Cargo refuses it; what it names is not known to belong to a crate.
    (
        "m/cargo-no-package",
        "cargo:deep",
        &[("Cargo.toml", "[dependencies]\nleft = \"1\"\n")],
        Unclaimed(1),
    ),
    (
        "m/nuget-computed-id",
        "nuget:deep",
        &[
            (
                "App.csproj",
                "<Project>\n  <ItemGroup><PackageReference Include=\"$(Extra)\" Version=\"1.0.0\" /></ItemGroup>\n</Project>\n",
            ),
            ("packages.config", PACKAGES_CONFIG),
        ],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    // Ordinary projects with more than one file: no manifest is unread.
    (
        "h/uv",
        "pypi:deep",
        &[
            (
                "pyproject.toml",
                "[project]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"left>=1; python_version >= '3.9'\"]\n\n[project.optional-dependencies]\nall = [\"app[x]\"]\nx = [\"left\"]\n\n[dependency-groups]\ndev = [\"deep\"]\n",
            ),
            ("setup.py", "from setuptools import setup\n\nsetup()\n"),
            ("uv.lock", UV_LOCK),
        ],
        Read,
    ),
    (
        "h/pip-layers",
        "pypi:deep",
        &[
            ("requirements/base.in", "left>=1\n"),
            (
                "requirements/base.txt",
                "#\n# This file is autogenerated by pip-compile with Python 3.11\n#\ndeep==4.17.0\n    # via left\nleft==1.0.0\n    # via -r requirements/base.in\n",
            ),
        ],
        Read,
    ),
    (
        "h/go",
        "go:example.com/deep",
        &[(
            "go.mod",
            "module example.com/app\n\ngo 1.24\n\ntoolchain go1.24.1\n\ngodebug default=go1.21\n\ntool example.com/left/cmd/x\n\nrequire example.com/left v1.0.0\n\nrequire example.com/deep v4.17.0 // indirect\n\nreplace example.com/left => example.com/fork v1.0.1\n\nretract v0.1.0\n",
        )],
        Read,
    ),
    (
        "h/maven",
        "maven:org.ex:deep",
        &[
            (
                "pom.xml",
                "<project>\n  <groupId>org.ex</groupId>\n  <artifactId>root</artifactId>\n  <version>1.0</version>\n  <packaging>pom</packaging>\n  <modules><module>a</module></modules>\n  <properties><left.version>1.0</left.version></properties>\n</project>\n",
            ),
            (
                "a/pom.xml",
                "<project>\n  <parent><groupId>org.ex</groupId><artifactId>root</artifactId><version>1.0</version></parent>\n  <artifactId>a</artifactId>\n  <dependencies>\n    <dependency><groupId>org.ex</groupId><artifactId>left</artifactId><version>${left.version}</version></dependency>\n  </dependencies>\n</project>\n",
            ),
        ],
        Unread {
            modules: 2,
            locked: 0,
        },
    ),
    (
        "h/gradle",
        "maven:org.ex:deep",
        &[
            (
                "settings.gradle.kts",
                "rootProject.name = \"app\"\ninclude(\":lib\")\n",
            ),
            (
                "gradle/libs.versions.toml",
                "[versions]\nleft = \"1.0\"\n\n[libraries]\nleft = { module = \"org.ex:left\", version.ref = \"left\" }\n\n[plugins]\nk = { id = \"org.ex.k\", version = \"1.0\" }\n",
            ),
            ("build.gradle.kts", "plugins {\n    java\n}\n"),
            (
                "lib/build.gradle.kts",
                "plugins {\n    `java-library`\n}\n\ndependencies {\n    implementation(libs.left)\n}\n",
            ),
        ],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    (
        "h/nuget",
        "nuget:deep",
        &[
            (
                "Directory.Packages.props",
                "<Project>\n  <PropertyGroup><ManagePackageVersionsCentrally>true</ManagePackageVersionsCentrally></PropertyGroup>\n  <ItemGroup><PackageVersion Include=\"Left\" Version=\"1.0.0\" /></ItemGroup>\n</Project>\n",
            ),
            (
                "src/App.csproj",
                "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup>\n  <ItemGroup><PackageReference Include=\"Left\" /></ItemGroup>\n</Project>\n",
            ),
            ("src/packages.lock.json", NUGET_LOCK),
        ],
        Read,
    ),
    (
        "h/cargo",
        "cargo:deep",
        &[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"app\"]\n\n[workspace.dependencies]\nleft = \"1\"\n",
            ),
            (
                "app/Cargo.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nleft = { workspace = true }\n",
            ),
            ("Cargo.lock", CARGO_LOCK),
        ],
        Unread {
            modules: 1,
            locked: 1,
        },
    ),
    // More files than an entry names, one with a line break in its path.
    (
        "u/cargo-many",
        "cargo:deep",
        &[
            ("a\nsnapshot: x/Cargo.toml", "[package\n"),
            (
                "axxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxaxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxaxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxaxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx/Cargo.toml",
                "[package\n",
            ),
            (
                "bxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxbxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxbxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxbxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx/Cargo.toml",
                "[package\n",
            ),
            (
                "cxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxcxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxcxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxcxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx/Cargo.toml",
                "[package\n",
            ),
            (
                "dxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxdxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxdxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxdxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx/Cargo.toml",
                "[package\n",
            ),
            (
                "exxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxexxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxexxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxexxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx/Cargo.toml",
                "[package\n",
            ),
            (
                "fxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxfxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxfxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxfxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx/Cargo.toml",
                "[package\n",
            ),
        ],
        Unclaimed(7),
    ),
    // Dependencies only the build can name, and values that hold none.
    (
        "c/gradle",
        "maven:org.ex:deep",
        &[
            ("settings.gradle", SETTINGS),
            (
                "build.gradle",
                "plugins { id 'java' }\n\ndependencies {\n    implementation(System.getenv('LIB'))\n}\n",
            ),
        ],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    (
        "c/setup-version",
        "pypi:deep",
        &[(
            "setup.py",
            "from setuptools import setup\nsetup(name=\"app\", version=open(\"v\").read(), install_requires=[\"left\"], extras_require={})\n",
        )],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    (
        "c/setup-cfg-file",
        "pypi:deep",
        &[
            (
                "setup.cfg",
                "[metadata]\nname = app\nversion = attr: app.v\n\n[options]\ninstall_requires = file: requirements.txt\n",
            ),
            ("requirements.txt", COMPILED),
        ],
        Partial(1),
    ),
    (
        "c/dynamic-file",
        "pypi:deep",
        &[
            (
                "pyproject.toml",
                "[project]\nname = \"app\"\ndynamic = [\"version\", \"dependencies\"]\n\n[tool.setuptools.dynamic]\ndependencies = { file = [\"requirements.txt\"] }\n",
            ),
            ("requirements.txt", "left==1.0.0\n"),
        ],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    // The parent, which bob does not see, defines the property.
    (
        "c/pom-child",
        "maven:org.ex:deep",
        &[(
            "pom.xml",
            "<project>\n  <parent><groupId>org.ex</groupId><artifactId>up</artifactId><version>1.0</version><relativePath/></parent>\n  <artifactId>child</artifactId>\n  <dependencies>\n    <dependency><groupId>${left.group}</groupId><artifactId>left</artifactId><version>1.0</version></dependency>\n  </dependencies>\n</project>\n",
        )],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    (
        "c/pom-parent",
        "maven:org.ex:deep",
        &[(
            "pom.xml",
            "<project>\n  <groupId>org.ex</groupId>\n  <artifactId>up</artifactId>\n  <version>1.0</version>\n  <packaging>pom</packaging>\n  <properties><left.group>org.ex</left.group></properties>\n</project>\n",
        )],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    // Lockfiles whose packages no package.json here declares.
    (
        "l/workspace-gone",
        "npm:deep",
        &[
            ("package.json", r#"{"name": "r", "workspaces": ["sub/x"]}"#),
            ("package-lock.json", NPM_LOCK),
        ],
        Unread {
            modules: 1,
            locked: 1,
        },
    ),
    (
        "l/workspace-example",
        "npm:deep",
        &[
            (
                "package.json",
                r#"{"name": "r", "workspaces": ["examples/*"]}"#,
            ),
            ("examples/a/package.json", NPM_PKG),
            ("package-lock.json", NPM_LOCK),
        ],
        Unread {
            modules: 1,
            locked: 1,
        },
    ),
    (
        "l/name-only-yarn",
        "npm:deep",
        &[
            ("package.json", r#"{"name": "app"}"#),
            ("yarn.lock", YARN_LOCK),
        ],
        Unread {
            modules: 1,
            locked: 1,
        },
    ),
    (
        "l/name-only-pnpm",
        "npm:deep",
        &[
            ("package.json", r#"{"name": "app"}"#),
            ("pnpm-lock.yaml", PNPM_LOCK),
        ],
        Unread {
            modules: 1,
            locked: 1,
        },
    ),
    (
        "l/name-only-bun",
        "npm:deep",
        &[("package.json", r#"{"name": "app"}"#), ("bun.lock", "{}\n")],
        Unread {
            modules: 1,
            locked: 1,
        },
    ),
    // The lockfile of a project without packages.
    (
        "l/npm-empty-lock",
        "npm:deep",
        &[
            ("package.json", r#"{"name": "app", "version": "1.0.0"}"#),
            (
                "package-lock.json",
                r#"{"name": "app", "lockfileVersion": 3, "packages": {"": {"name": "app", "version": "1.0.0"}}}"#,
            ),
        ],
        Nothing,
    ),
    // The root declares nothing, its member does: one module is not read.
    (
        "l/workspace",
        "npm:deep",
        &[
            (
                "package.json",
                r#"{"name": "r", "private": true, "workspaces": ["packages/*"]}"#,
            ),
            ("packages/a/package.json", NPM_PKG),
            ("yarn.lock", YARN_LOCK),
        ],
        Unread {
            modules: 1,
            locked: 1,
        },
    ),
    (
        "s/gitmodules-broken",
        "npm:deep",
        &[(".gitmodules", "[submodule \"x\n\tpath = x\n")],
        Nothing,
    ),
    (
        "u/py-broken",
        "pypi:deep",
        &[("pyproject.toml", "[project\nname = \"app\"\n")],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    (
        "u/py-line",
        "pypi:deep",
        &[("requirements.txt", "left==1.0\nnot a requirement !!\n")],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    (
        "u/catalog-broken",
        "maven:org.ex:deep",
        &[
            ("settings.gradle", SETTINGS),
            ("gradle/libs.versions.toml", "[libraries\nleft = \n"),
        ],
        Unclaimed(1),
    ),
    (
        "u/csproj-two-broken",
        "nuget:deep",
        &[("A.csproj", CSPROJ_BROKEN), ("B.csproj", CSPROJ_BROKEN)],
        Unclaimed(2),
    ),
    // Broken on purpose, in a folder that is not the product's.
    (
        "u/npm-example",
        "npm:deep",
        &[
            ("package.json", r#"{"name": "app", "version": "1.0.0"}"#),
            ("examples/bad/package.json", "{\n"),
        ],
        Nothing,
    ),
    // Requirements files that only look compiled.
    (
        "p/edited",
        "pypi:deep",
        &[("requirements.txt", PIP_EDITED)],
        Partial(1),
    ),
    (
        "p/comment",
        "pypi:deep",
        &[("requirements.txt", PIP_COMMENT)],
        Partial(1),
    ),
    (
        "p/sections",
        "pypi:deep",
        &[("requirements.txt", PIP_SECTIONS)],
        Partial(1),
    ),
    (
        "p/cut",
        "pypi:deep",
        &[("requirements.txt", PIP_CUT)],
        Partial(1),
    ),
    (
        "p/annotated",
        "pypi:deep",
        &[("requirements.txt", PIP_ANNOTATED)],
        Read,
    ),
    (
        "p/in",
        "pypi:deep",
        &[
            ("requirements/base.in", "left\n"),
            ("requirements/base.txt", COMPILED),
        ],
        Read,
    ),
    (
        "p/in-stale",
        "pypi:deep",
        &[
            ("requirements/base.in", "left\ntool\n"),
            ("requirements/base.txt", COMPILED),
        ],
        Partial(1),
    ),
    // The compiled file may be of another input: not known to cover it.
    (
        "p/from-pyproject",
        "pypi:deep",
        &[
            ("pyproject.toml", UV_MEMBER),
            ("requirements.txt", COMPILED),
        ],
        Partial(1),
    ),
    (
        "p/lock-and-unread",
        "pypi:deep",
        &[
            ("pyproject.toml", PYPROJECT),
            ("uv.lock", UV_LOCK),
            ("requirements-dev.txt", "!!!\n"),
        ],
        Partial(1),
    ),
    // Lockfiles that do not list a declared package.
    (
        "p/uv-uncovered",
        "pypi:deep",
        &[
            (
                "pyproject.toml",
                "[project]\nname = \"app\"\ndependencies = [\"left>=1\", \"tool\"]\n",
            ),
            ("uv.lock", UV_LOCK),
        ],
        Partial(1),
    ),
    (
        "p/poetry-uncovered",
        "pypi:deep",
        &[
            (
                "pyproject.toml",
                "[tool.poetry]\nname = \"app\"\n\n[tool.poetry.dependencies]\npython = \"^3.9\"\nleft = \"^1.0\"\ntool = \"*\"\n",
            ),
            ("poetry.lock", POETRY_LOCK),
        ],
        Partial(1),
    ),
    // The root is whole; the member's own directory has no lockfile.
    (
        "p/uv-workspace",
        "pypi:deep",
        &[
            ("pyproject.toml", UV_ROOT),
            ("uv.lock", UV_LOCK_WORKSPACE),
            ("member/pyproject.toml", UV_MEMBER),
        ],
        Partial(1),
    ),
    // Another project of the repository is no package that a lockfile lists,
    // and a package that it does not list is none of the projects.
    (
        "p/poetry-project",
        "pypi:deep",
        &[
            (
                "pyproject.toml",
                "[project]\nname = \"app\"\ndependencies = [\"left>=1\", \"member\"]\n",
            ),
            ("poetry.lock", POETRY_LOCK),
            ("other/pyproject.toml", "[project]\nname = \"member\"\n"),
        ],
        Read,
    ),
    (
        "p/poetry-no-project",
        "pypi:deep",
        &[
            (
                "pyproject.toml",
                "[project]\nname = \"app\"\ndependencies = [\"left>=1\", \"tool\"]\n",
            ),
            ("poetry.lock", POETRY_LOCK),
            ("other/pyproject.toml", "[project]\nname = \"member\"\n"),
        ],
        Partial(1),
    ),
    // Only a uv.lock in a folder above can be the one of a workspace: not a
    // poetry.lock, and not one beside another project.
    (
        "p/below-poetry",
        "pypi:deep",
        &[
            ("pyproject.toml", PYPROJECT),
            ("poetry.lock", POETRY_LOCK),
            ("member/pyproject.toml", UV_MEMBER),
        ],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    // A member with a lockfile of its own.
    (
        "p/uv-own-lock",
        "pypi:deep",
        &[
            ("pyproject.toml", PYPROJECT),
            ("uv.lock", UV_LOCK),
            ("member/pyproject.toml", UV_MEMBER),
            ("member/uv.lock", UV_LOCK_MEMBER),
        ],
        Read,
    ),
    (
        "p/uv-lock-beside",
        "pypi:deep",
        &[
            ("a/pyproject.toml", PYPROJECT),
            ("a/uv.lock", UV_LOCK),
            ("b/pyproject.toml", UV_MEMBER),
        ],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    (
        "p/nuget-uncovered",
        "nuget:deep",
        &[
            ("App.csproj", CSPROJ_TWO),
            ("packages.lock.json", NUGET_LOCK),
        ],
        Partial(1),
    ),
    (
        "p/nuget-projects",
        "nuget:deep",
        &[
            ("App/App.csproj", CSPROJ_REF),
            ("App/packages.lock.json", NUGET_LOCK),
            ("Lib/Lib.csproj", CSPROJ_OLD),
        ],
        Read,
    ),
    // A project outside the snapshot is no package the lockfile must list.
    (
        "p/nuget-project-elsewhere",
        "nuget:deep",
        &[
            ("App/App.csproj", CSPROJ_REF),
            ("App/packages.lock.json", NUGET_LOCK),
        ],
        Read,
    ),
    // `packages.config` lists every package only when it is alone.
    (
        "p/nuget-config-mixed",
        "nuget:deep",
        &[("App.csproj", CSPROJ), ("packages.config", PACKAGES_CONFIG)],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    (
        "p/go-cut",
        "go:example.com/deep",
        &[("go.mod", GO_MOD_CUT)],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    // What the script plugin adds is not known to be locked.
    (
        "p/gradle-script-plugin",
        "maven:org.ex:deep",
        &[
            ("settings.gradle", SETTINGS),
            (
                "build.gradle",
                "plugins { id 'java' }\n\napply from: 'more.gradle'\n\ndependencyLocking { lockAllConfigurations() }\n\ndependencies {\n    implementation 'org.ex:left:1.0'\n}\n",
            ),
            ("gradle.lockfile", GRADLE_LOCK),
        ],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    // The build script's own classpath is not in `gradle.lockfile`.
    (
        "p/gradle-classpath",
        "maven:org.ex:deep",
        &[
            ("settings.gradle", SETTINGS),
            (
                "build.gradle",
                "buildscript {\n    dependencies {\n        classpath 'org.ex:tool:1.0'\n    }\n}\n\nplugins { id 'java' }\n\ndependencyLocking { lockAllConfigurations() }\n\ndependencies {\n    implementation 'org.ex:left:1.0'\n}\n",
            ),
            ("gradle.lockfile", GRADLE_LOCK),
        ],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    // Locked for the main classpath only; the tests' one is not.
    (
        "p/gradle-other-scope",
        "maven:org.ex:deep",
        &[
            ("settings.gradle", SETTINGS),
            (
                "build.gradle",
                "plugins { id 'java' }\n\nconfigurations { compileClasspath { resolutionStrategy.activateDependencyLocking() } }\n// dependencyLocking\n\ndependencies {\n    testImplementation 'org.ex:left:1.0'\n}\n",
            ),
            ("gradle.lockfile", GRADLE_LOCK),
        ],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    // A published package that names `left` for its users to install.
    (
        "p/npm-peer",
        "npm:deep",
        &[(
            "package.json",
            r#"{"name": "app", "version": "1.0.0", "peerDependencies": {"left": "^1.0.0"}, "dependencies": {"other": "^1.0.0"}}"#,
        )],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    link!("o/link-npm", "npm:deep", "package.json"),
    link!("o/link-cargo", "cargo:deep", "Cargo.toml"),
    link!("o/link-py", "pypi:deep", "pyproject.toml"),
    link!("o/link-pom", "maven:org.ex:deep", "pom.xml"),
    link!("o/link-csproj", "nuget:deep", "App.csproj"),
    // A lockfile that is a link, and no manifest beside it.
    link!("o/link-npm-lock", "npm:deep", "package-lock.json"),
    link!("o/link-cargo-lock", "cargo:deep", "Cargo.lock"),
    link!("o/link-uv-lock", "pypi:deep", "uv.lock"),
    link!("o/link-poetry-lock", "pypi:deep", "poetry.lock"),
    link!("o/link-nuget-lock", "nuget:deep", "packages.lock.json"),
    odd_path!("o/path-npm", "npm:deep", "package.json", NPM_PKG),
    odd_path!("o/path-cargo", "cargo:deep", "Cargo.toml", CARGO_TOML),
    odd_path!("o/path-py", "pypi:deep", "pyproject.toml", PYPROJECT),
    odd_path!("o/path-pom", "maven:org.ex:deep", "pom.xml", POM),
    odd_path!("o/path-csproj", "nuget:deep", "App.csproj", CSPROJ),
    odd_bytes!(
        "o/bytes-npm",
        "npm:deep",
        "package.json",
        r#"{"name": "app", "dependencies": {"left": "^1.0.0"}}"#
    ),
    odd_bytes!(
        "o/bytes-cargo",
        "cargo:deep",
        "Cargo.toml",
        "[package]\nname = \"app\"\n\n[dependencies]\nleft = \"1\"\n# "
    ),
    // A folder with a Python manifest is a module, read or not.
    (
        "o/bytes-py",
        "pypi:deep",
        &[(
            "pyproject.toml",
            "[project]\nname = \"app\"\ndependencies = [\"left>=1\"]\n# \u{F8FF}\n",
        )],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    odd_bytes!(
        "o/bytes-pom",
        "maven:org.ex:deep",
        "pom.xml",
        "<project><artifactId>app</artifactId></project>"
    ),
    odd_bytes!(
        "o/bytes-csproj",
        "nuget:deep",
        "App.csproj",
        "<Project><ItemGroup/></Project>"
    ),
    // Links and odd paths that are no manifest, or one in an example.
    (
        "o/healthy",
        "npm:deep",
        &[
            ("package.json", r#"{"name": "app", "version": "1.0.0"}"#),
            ("README.md", "link:docs/secret-target.md"),
            ("docs/a\u{F8FF}.md", "text"),
            ("notes.txt", "\u{F8FF}"),
            ("examples/x/package.json", "link:../secret-target"),
            ("examples/y\u{F8FF}/package.json", NPM_PKG),
        ],
        Nothing,
    ),
    // One of each kind of note that a file is not read in full. bob sees one
    // of the two Gradle repositories, and none of the others.
    (
        "x/gradle-adds",
        "maven:org.ex:deep",
        &[
            ("settings.gradle", SETTINGS),
            (
                "build.gradle",
                "plugins { id 'java' }\nproject.dependencies.add('implementation', 'org.ex:left:1.0')\n",
            ),
        ],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    (
        "x/gradle-applies",
        "maven:org.ex:deep",
        &[
            ("settings.gradle", SETTINGS),
            ("build.gradle", "apply from: 'gone.gradle'\n"),
        ],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    (
        "x/cargo-member",
        "cargo:deep",
        &[("Cargo.toml", "[workspace]\nmembers = [\"gone\"]\n")],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    (
        "x/npm-link",
        "npm:deep",
        &[
            (
                "package.json",
                r#"{"name": "app", "workspaces": ["packages/*"]}"#,
            ),
            ("packages/a", "link:../secret-target"),
        ],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    // Its parent is in no repository.
    (
        "x/pom-outside",
        "maven:org.ex:deep",
        &[(
            "pom.xml",
            "<project>\n  <parent><groupId>org.gone</groupId><artifactId>up</artifactId><version>1.0</version><relativePath/></parent>\n  <artifactId>child</artifactId>\n  <modules><module>gone</module></modules>\n</project>\n",
        )],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    // It may publish what others depend on.
    (
        "x/setup-name",
        "pypi:deep",
        &[(
            "setup.py",
            "from setuptools import setup\nsetup(name=NAME, install_requires=REQUIRES)\n",
        )],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
    (
        "x/nuget-import",
        "nuget:deep",
        &[(
            "App.csproj",
            r#"<Project><Import Project="eng/deps.proj" Condition="Exists('eng/deps.proj')"/></Project>"#,
        )],
        Unread {
            modules: 1,
            locked: 0,
        },
    ),
];

/// A second branch, only on `n/npm`: one more npm module.
const SIDE: Files = &[
    ("package.json", NPM_PKG),
    (
        "side/package.json",
        r#"{"name": "zside", "dependencies": {"left": "^1.0.0"}}"#,
    ),
];

/// A second branch, only on `n/go-none`: a manifest that is not read.
const SIDE_BROKEN: Files = &[("package.json", "{\n")];

/// A second branch, only on `o/healthy`: a link, and a path that is not
/// UTF-8.
const SIDE_ODD: Files = &[
    ("web/package.json", "link:../secret-target/package.json"),
    ("a\u{F8FF}/package.json", NPM_PKG),
];

fn git(dir: &Path, args: &[&str]) -> String {
    git_with(dir, args, b"")
}

fn git_with(dir: &Path, args: &[&str], input: &[u8]) -> String {
    let mut child = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "-c",
            "gc.autoDetach=false",
            "-c",
            "init.defaultBranch=main",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.test")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.test")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// `s` with every [`BAD`] as the byte 0xff.
fn raw(s: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, part) in s.split(BAD).enumerate() {
        if i > 0 {
            out.push(0xff);
        }
        out.extend_from_slice(part.as_bytes());
    }
    out
}

fn commit(work: &Path, branch: &str, files: Files) {
    git(work, &["checkout", "-q", "--orphan", branch]);
    for entry in std::fs::read_dir(work).unwrap() {
        let p = entry.unwrap().path();
        if p.file_name().is_some_and(|n| n != ".git") {
            if p.is_dir() {
                std::fs::remove_dir_all(&p).unwrap();
            } else {
                std::fs::remove_file(&p).unwrap();
            }
        }
    }
    // Not every file system takes a link or a name that is not UTF-8, so
    // those go to git's index only.
    let mut odd = Vec::new();
    for (path, body) in files {
        let link = body.strip_prefix(LINK);
        if link.is_some() || path.contains(BAD) {
            let mode = if link.is_some() { "120000" } else { "100644" };
            let text = raw(link.unwrap_or(body));
            let oid = git_with(work, &["hash-object", "-w", "--stdin"], &text);
            odd.extend_from_slice(format!("{mode} {oid}\t").as_bytes());
            odd.extend(raw(path));
            odd.push(0);
            continue;
        }
        let f = work.join(path);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(&f, raw(body)).unwrap();
    }
    git(work, &["add", "-A"]);
    git_with(work, &["update-index", "-z", "--add", "--index-info"], &odd);
    git(work, &["commit", "-qm", branch]);
}

fn make_corpus(root: &Path) -> Manifest {
    let mut repos = Vec::new();
    for (id, _, files, _) in CASES {
        let name = id.replace('/', "_");
        let mirror = root.join(&name);
        std::fs::create_dir_all(&mirror).unwrap();
        git(&mirror, &["init", "-q"]);
        let mut branches = vec!["main"];
        if *id == "n/npm" {
            commit(&mirror, "side", SIDE);
            branches.push("side");
        }
        if *id == "n/go-none" {
            commit(&mirror, "side", SIDE_BROKEN);
            branches.push("side");
        }
        if *id == "o/healthy" {
            commit(&mirror, "side", SIDE_ODD);
            branches.push("side");
        }
        commit(&mirror, "main", files);
        git(&mirror, &["config", "core.bare", "true"]);
        let refs = branches
            .iter()
            .map(|b| {
                let full = format!("refs/heads/{b}");
                RefEntry {
                    commit: git(&mirror, &["rev-parse", &full]),
                    root_tree: git(&mirror, &["rev-parse", &format!("{full}^{{tree}}")]),
                    name: full,
                }
            })
            .collect();
        repos.push(RepoEntry {
            repo_id: id.to_string(),
            host: "h".into(),
            clone_url: format!("https://h.invalid/{name}.git"),
            mirror_path: mirror.join(".git"),
            hash_algo: HashAlgo::default(),
            default_branch: "refs/heads/main".into(),
            refs,
        });
    }
    repos.sort_by(|a, b| a.repo_id.cmp(&b.repo_id));
    let m = Manifest {
        format_version: 1,
        tier: "indirect".into(),
        repos,
    };
    m.validate().unwrap();
    m
}

fn restrict(m: &Manifest, keep: fn(&str, &str) -> bool) -> Manifest {
    let mut r = m.clone();
    for repo in &mut r.repos {
        let id = repo.repo_id.clone();
        repo.refs.retain(|rf| keep(&id, &rf.name));
    }
    r.repos.retain(|repo| !repo.refs.is_empty());
    r.validate().unwrap();
    r
}

fn build_index(m: &Manifest, dir: &Path) -> Arc<dyn IndexSnapshot> {
    std::fs::create_dir_all(dir).unwrap();
    SpikeEngine::legacy_d2().index(m, dir).unwrap();
    Arc::new(SpikeSnapshot::open(m, dir, 1).unwrap())
}

fn build_graph(m: &Manifest, path: &Path) -> PathBuf {
    let owned = lanternfish_deps::default_parsers();
    let parsers: Vec<&dyn EcosystemParser> = owned.iter().map(|p| p.as_ref()).collect();
    let mut cache = ExtractCache::default();
    let mut corpus = lanternfish_deps::extract_corpus_with(
        m,
        &[],
        &parsers,
        &Limits::DEFAULT,
        Some(&mut cache),
        |_| {},
    )
    .unwrap();
    let resolved = lanternfish_deps::resolve::resolve(&mut corpus);
    lanternfish_deps::store::write_with(path, &corpus, &resolved, &[], None).unwrap();
    path.to_path_buf()
}

struct Side {
    snap: Arc<dyn IndexSnapshot>,
    graph: PathBuf,
}

struct Fixture {
    dir: PathBuf,
    m: Manifest,
    full: Side,
}

fn side(m: &Manifest, dir: &Path, name: &str) -> Side {
    Side {
        snap: build_index(m, &dir.join(format!("idx-{name}"))),
        graph: build_graph(m, &dir.join(format!("{name}.db"))),
    }
}

fn fixture() -> &'static Fixture {
    static F: OnceLock<Fixture> = OnceLock::new();
    F.get_or_init(|| {
        let dir = fixture_dir();
        let m = make_corpus(&dir.join("mirrors"));
        Fixture {
            full: side(&m, &dir, "full"),
            m,
            dir,
        }
    })
}

fn core_on(side: &Side, graph: &Path, vis: Arc<dyn Visibility>, arm: Arm) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(side.snap.clone())),
        vis,
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::new(arm, Some(DepsDb::open(graph).unwrap())).unwrap(),
            ..Default::default()
        },
    )
}

/// The full graph as `who` sees it, who may read `rules` only.
fn restricted(who: &str, rules: &[&str], arm: Arm) -> Core {
    let vis = RefSetVisibility::from_rules([(who, rules)], ManualClock::fixed().now()).unwrap();
    let f = fixture();
    core_on(&f.full, &f.full.graph, Arc::new(vis), arm)
}

fn answer(core: &Core, who: &str, tool: &str, args: &Value) -> Value {
    match tools::call(core, &Principal::user(who), tool, args, CancelToken::new()) {
        Ok(o) => json!({"ok": o.structured, "text": o.text}),
        Err(e) => json!({"err": e.to_json(), "text": tools::error_text(&e)}),
    }
}

/// The three calls that ask for the indirect package `c` of `repo`.
fn asking(repo: &str, c: &str) -> [(&'static str, Value); 3] {
    [
        (
            "lf_deps_dependents",
            json!({"coordinate": c, "include_transitive": true}),
        ),
        ("lf_deps_resolved_versions", json!({"coordinate": c})),
        (
            "lf_deps_build_facts",
            json!({"repo": repo, "coordinate": c, "include_lock_only": true}),
        ),
    ]
}

fn entries(a: &Value) -> Vec<&Value> {
    a["ok"]["skipped"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| s["reason"] == json!("indirect_not_read"))
        .collect()
}

/// `a` says `modules` modules were not read, `locked` of them with a
/// lockfile and the others with none, once, and is not complete.
fn assert_disclosed(a: &Value, modules: u64, locked: u64) {
    assert_gap(a, Unread { modules, locked }.gap());
}

fn assert_gap(a: &Value, g: Gap) {
    assert_eq!(a["ok"]["complete"], json!(false), "{a}");
    let e = entries(a);
    assert_eq!(e.len(), 1, "{a}");
    let count = g.locked + g.none + g.partial + g.unclaimed;
    assert_eq!(e[0]["count"], json!(count), "{a}");
    let hint = e[0]["suggested"]["hint"].as_str().unwrap();
    for (n, why) in [
        (g.locked, "with a lockfile that is not read in full"),
        (g.none, "with no lockfile that lists every package"),
        (g.partial, "that may not list every package"),
        (g.unclaimed, "that gave no module"),
    ] {
        assert_eq!(hint.contains(why), n > 0, "{g:?}: {hint}");
    }
    let mut said = 0;
    for part in hint.split(&[':', ','][..]) {
        let mut w = part.split_whitespace();
        if let (Some(Ok(n)), Some("with" | "dependency")) = (w.next().map(str::parse), w.next()) {
            said += u64::to_owned(&n);
        }
    }
    assert_eq!(said, count, "{hint}");
    assert!(
        a["text"].as_str().unwrap().contains("indirect_not_read"),
        "the text says it too: {a}"
    );
}

/// `a` names these build requirements, once, and lacks nothing else.
fn assert_built(a: &Value, names: &str) {
    assert_eq!(a["ok"]["complete"], json!(false), "{a}");
    let said = a["ok"]["skipped"].as_array().unwrap();
    assert_eq!(said.len(), 1, "{a}");
    assert_eq!(said[0]["reason"], json!("build_requirements_not_read"));
    let hint = said[0]["suggested"]["hint"].as_str().unwrap();
    assert!(
        hint.contains(&format!("pyproject.toml ({names})")),
        "{hint}"
    );
}

fn assert_complete(a: &Value) {
    assert_eq!(a["ok"]["complete"], json!(true), "{a}");
    assert!(entries(a).is_empty(), "{a}");
}

fn case(repo: &str) {
    let (_, c, _, want) = CASES.iter().find(|(r, ..)| *r == repo).unwrap();
    let rule = format!("{repo}@refs/heads/main");
    let core = restricted("u", &[&rule], Arm::Deps);
    for (tool, args) in asking(repo, c) {
        let a = answer(&core, "u", tool, &args);
        eprintln!("{repo} {tool}: {a}");
        let rows = a["ok"]["results"]["results"].as_array().unwrap().len();
        match *want {
            Read => {
                assert_complete(&a);
                assert!(rows > 0, "{a}");
            }
            Nothing => {
                assert_complete(&a);
                assert_eq!(rows, 0, "{a}");
            }
            Built(names) => {
                assert_built(&a, names);
                assert!(rows > 0, "{a}");
            }
            _ => assert_gap(&a, want.gap()),
        }
    }
}

macro_rules! cases {
    ($($name:ident: $repo:literal,)*) => {
        $(#[test] fn $name() { case($repo); })*
        /// Every case of the table is a test.
        #[test]
        fn every_case_is_tested() {
            let tested = [$($repo),*];
            for (r, ..) in CASES {
                assert!(tested.contains(r), "{r}");
            }
        }
    };
}
cases! {
    npm_lockfile_entries_are_disclosed: "n/npm",
    yarn_lockfile_entries_are_disclosed: "n/yarn",
    pnpm_lockfile_entries_are_disclosed: "n/pnpm",
    bun_lockfile_is_disclosed: "n/bun",
    an_unknown_npm_lockfile_version_is_disclosed: "n/npm-v4",
    an_unknown_pnpm_lockfile_version_is_disclosed: "n/pnpm-v13",
    npm_without_a_lockfile_is_disclosed: "n/npm-nolock",
    npm_with_no_dependency_misses_nothing: "n/npm-empty",
    cargo_lockfile_entries_are_disclosed: "n/cargo",
    cargo_without_a_lockfile_is_disclosed: "n/cargo-nolock",
    go_mod_lists_every_module: "n/go",
    go_mod_before_1_17_is_disclosed: "n/go-old",
    go_mod_with_no_require_misses_nothing: "n/go-none",
    go_work_member_is_disclosed: "n/go-work",
    uv_lock_is_read_in_full: "n/uv",
    a_uv_lock_beside_build_requirements_is_disclosed: "n/uv-build",
    a_uv_lock_that_lists_the_build_requirements_is_read_in_full: "n/uv-build-listed",
    a_uv_lock_of_an_unknown_format_is_disclosed: "n/uv-new",
    a_poetry_lock_of_an_unknown_format_is_disclosed: "n/poetry-new",
    a_nuget_lock_of_an_unknown_format_is_disclosed: "n/nuget-new",
    a_lone_pipfile_is_disclosed: "n/pipfile",
    poetry_lock_is_read_in_full: "n/poetry",
    a_cut_poetry_lock_is_disclosed: "n/poetry-cut",
    compiled_requirements_are_read_in_full: "n/pip-compiled",
    plain_requirements_are_disclosed: "n/pip-plain",
    a_requirements_file_beside_a_lock_is_disclosed: "n/py-mixed",
    python_without_a_lockfile_is_disclosed: "n/py-nolock",
    pdm_lock_is_disclosed: "n/pdm",
    a_computed_setup_py_is_disclosed: "n/setup-computed",
    a_computed_setup_py_beside_a_build_requirement_is_disclosed: "n/setup-build",
    a_computed_setup_py_beside_compiled_requirements_is_disclosed: "n/setup-compiled",
    dynamic_dependencies_are_disclosed: "n/py-dynamic",
    nuget_lock_is_read_in_full: "n/nuget",
    packages_config_lists_every_package: "n/nuget-config",
    nuget_without_a_lockfile_is_disclosed: "n/nuget-nolock",
    maven_is_disclosed: "n/maven",
    gradle_without_a_lockfile_is_disclosed: "n/gradle",
    gradle_lockfile_is_read_in_full: "n/gradle-locked",
    a_partly_locked_gradle_module_is_disclosed: "n/gradle-part",
    each_module_is_counted: "n/multi",
    a_lone_npm_lockfile_is_disclosed: "u/npm-lone",
    a_kotlin_js_yarn_lock_is_disclosed: "u/kotlin-js",
    an_unclaimed_lockfile_beside_an_empty_package_is_disclosed: "u/npm-empty",
    a_broken_package_json_is_disclosed: "u/npm-broken",
    a_lone_cargo_lock_is_disclosed: "u/cargo-lone",
    a_broken_cargo_toml_is_disclosed: "u/cargo-broken",
    a_cargo_lock_of_a_workspace_without_packages_is_disclosed: "u/cargo-virtual",
    a_broken_pom_is_disclosed: "u/pom-broken",
    a_lone_gradle_lockfile_is_disclosed: "u/gradle-lone",
    a_broken_csproj_is_disclosed: "u/csproj-broken",
    a_broken_csproj_beside_a_locked_one_is_disclosed: "u/nuget-one-broken",
    a_broken_csproj_in_a_locked_folder_is_disclosed: "u/nuget-same-folder",
    a_broken_props_file_is_disclosed: "u/nuget-props-broken",
    an_edited_compiled_file_is_disclosed: "p/edited",
    a_via_comment_does_not_make_a_compiled_file: "p/comment",
    section_comments_do_not_make_a_compiled_file: "p/sections",
    a_compiled_file_with_an_unread_line_is_disclosed: "p/cut",
    a_compiled_file_without_its_header_is_read_in_full: "p/annotated",
    a_compiled_file_covers_its_input: "p/in",
    a_compiled_file_older_than_its_input_is_disclosed: "p/in-stale",
    a_manifest_beside_a_compiled_file_is_disclosed: "p/from-pyproject",
    an_unread_requirements_file_beside_a_lock_is_disclosed: "p/lock-and-unread",
    a_uv_lock_without_a_declared_package_is_disclosed: "p/uv-uncovered",
    a_poetry_lock_without_a_declared_package_is_disclosed: "p/poetry-uncovered",
    a_uv_workspace_member_is_disclosed_and_its_root_is_not: "p/uv-workspace",
    a_poetry_lock_covers_a_project_of_the_repository: "p/poetry-project",
    a_poetry_lock_does_not_cover_a_package_that_is_no_project: "p/poetry-no-project",
    a_project_below_a_poetry_lock_has_no_lockfile: "p/below-poetry",
    a_member_with_its_own_uv_lock_is_read_in_full: "p/uv-own-lock",
    a_project_beside_a_uv_lock_has_no_lockfile: "p/uv-lock-beside",
    a_nuget_lock_without_a_declared_package_is_disclosed: "p/nuget-uncovered",
    a_nuget_lock_covers_a_project_reference: "p/nuget-projects",
    a_nuget_lock_covers_a_project_reference_elsewhere: "p/nuget-project-elsewhere",
    a_broken_example_is_not_counted: "u/npm-example",
    a_keyword_mapping_in_setup_py_is_disclosed: "m/setup-kwargs",
    a_keyword_mapping_beside_compiled_requirements_is_disclosed: "m/setup-kwargs-compiled",
    a_cargo_toml_without_a_package_is_disclosed: "m/cargo-no-package",
    packages_config_beside_a_computed_package_id_is_disclosed: "m/nuget-computed-id",
    an_ordinary_uv_project_is_read_in_full: "h/uv",
    ordinary_compiled_requirements_are_read_in_full: "h/pip-layers",
    an_ordinary_go_module_is_read_in_full: "h/go",
    an_ordinary_maven_build_is_disclosed: "h/maven",
    an_ordinary_gradle_build_is_disclosed: "h/gradle",
    an_ordinary_nuget_project_is_read_in_full: "h/nuget",
    an_ordinary_cargo_workspace_is_disclosed: "h/cargo",
    many_broken_manifests_are_all_counted: "u/cargo-many",
    a_computed_gradle_dependency_is_disclosed: "c/gradle",
    a_setup_py_with_a_computed_version_is_disclosed: "c/setup-version",
    a_setup_cfg_that_reads_a_requirements_file_is_disclosed: "c/setup-cfg-file",
    a_pyproject_that_reads_a_requirements_file_is_disclosed: "c/dynamic-file",
    a_pom_with_a_property_of_its_parent_is_disclosed: "c/pom-child",
    a_parent_pom_is_disclosed: "c/pom-parent",
    a_lockfile_of_a_missing_workspace_member_is_disclosed: "l/workspace-gone",
    a_lockfile_of_an_example_member_is_disclosed: "l/workspace-example",
    a_yarn_lock_beside_an_empty_package_is_disclosed: "l/name-only-yarn",
    a_pnpm_lock_beside_an_empty_package_is_disclosed: "l/name-only-pnpm",
    a_bun_lock_beside_an_empty_package_is_disclosed: "l/name-only-bun",
    a_lockfile_without_packages_misses_nothing: "l/npm-empty-lock",
    a_workspace_root_is_not_counted_beside_its_members: "l/workspace",
    a_broken_gitmodules_has_no_indirect_packages: "s/gitmodules-broken",
    a_broken_pyproject_is_disclosed: "u/py-broken",
    a_requirements_file_with_an_unread_line_is_disclosed: "u/py-line",
    a_broken_version_catalog_is_disclosed: "u/catalog-broken",
    two_broken_manifests_in_one_folder_count_twice: "u/csproj-two-broken",
    packages_config_beside_a_package_reference_is_disclosed: "p/nuget-config-mixed",
    a_go_mod_with_an_unread_line_is_disclosed: "p/go-cut",
    a_locked_gradle_module_with_a_script_plugin_is_disclosed: "p/gradle-script-plugin",
    a_gradle_lockfile_without_a_declared_package_is_disclosed: "p/gradle-classpath",
    a_package_locked_for_another_configuration_is_disclosed: "p/gradle-other-scope",
    npm_peer_dependencies_are_disclosed: "p/npm-peer",
    a_package_json_that_is_a_link_is_disclosed: "o/link-npm",
    a_cargo_toml_that_is_a_link_is_disclosed: "o/link-cargo",
    a_pyproject_that_is_a_link_is_disclosed: "o/link-py",
    a_pom_that_is_a_link_is_disclosed: "o/link-pom",
    a_csproj_that_is_a_link_is_disclosed: "o/link-csproj",
    a_package_lock_that_is_a_link_is_disclosed: "o/link-npm-lock",
    a_cargo_lock_that_is_a_link_is_disclosed: "o/link-cargo-lock",
    a_uv_lock_that_is_a_link_is_disclosed: "o/link-uv-lock",
    a_poetry_lock_that_is_a_link_is_disclosed: "o/link-poetry-lock",
    a_nuget_lock_that_is_a_link_is_disclosed: "o/link-nuget-lock",
    a_package_json_at_a_path_that_is_not_utf8_is_disclosed: "o/path-npm",
    a_cargo_toml_at_a_path_that_is_not_utf8_is_disclosed: "o/path-cargo",
    a_pyproject_at_a_path_that_is_not_utf8_is_disclosed: "o/path-py",
    a_pom_at_a_path_that_is_not_utf8_is_disclosed: "o/path-pom",
    a_csproj_at_a_path_that_is_not_utf8_is_disclosed: "o/path-csproj",
    a_package_json_that_is_not_utf8_is_disclosed: "o/bytes-npm",
    a_cargo_toml_that_is_not_utf8_is_disclosed: "o/bytes-cargo",
    a_pyproject_that_is_not_utf8_is_disclosed: "o/bytes-py",
    a_pom_that_is_not_utf8_is_disclosed: "o/bytes-pom",
    a_csproj_that_is_not_utf8_is_disclosed: "o/bytes-csproj",
    links_and_odd_paths_of_other_files_miss_nothing: "o/healthy",
    a_gradle_script_that_adds_by_code_is_not_read: "x/gradle-adds",
    a_gradle_script_that_applies_another_is_not_read: "x/gradle-applies",
    a_cargo_workspace_without_its_member_is_not_read: "x/cargo-member",
    an_npm_workspace_with_a_linked_member_is_not_read: "x/npm-link",
    a_pom_without_its_module_is_not_read: "x/pom-outside",
    a_setup_py_with_a_computed_name_is_not_read: "x/setup-name",
    a_csproj_that_imports_an_unread_file_is_not_read: "x/nuget-import",
}

/// A call that does not ask for indirect packages is not marked
/// incomplete for them.
#[test]
fn a_call_that_does_not_ask_stays_complete() {
    let core = restricted("u", &["n/npm@refs/heads/main"], Arm::Deps);
    for c in ["npm:left", "npm:deep"] {
        for (tool, args) in [
            ("lf_deps_dependents", json!({"coordinate": c})),
            (
                "lf_deps_dependents",
                json!({"coordinate": c, "include_transitive": false}),
            ),
            (
                "lf_deps_resolved_versions",
                json!({"coordinate": c, "include_lock_only": false}),
            ),
            (
                "lf_deps_build_facts",
                json!({"repo": "n/npm", "coordinate": c}),
            ),
            ("lf_deps_build_facts", json!({"repo": "n/npm"})),
        ] {
            assert_complete(&answer(&core, "u", tool, &args));
        }
    }
    let a = answer(&core, "u", "lf_deps_impact", &json!({"repo": "n/npm"}));
    assert_complete(&a);
}

/// The manifests of a case that were not read in full.
fn broken_manifests(repo: &str) -> u64 {
    match repo {
        "u/npm-broken"
        | "u/cargo-broken"
        | "u/pom-broken"
        | "u/csproj-broken"
        | "u/nuget-one-broken"
        | "u/nuget-same-folder"
        | "u/nuget-props-broken"
        | "u/py-broken"
        | "u/py-line"
        | "u/catalog-broken"
        | "m/cargo-no-package"
        | "p/cut"
        | "p/lock-and-unread"
        | "p/go-cut" => 1,
        "s/gitmodules-broken" => 1,
        "u/csproj-two-broken" => 2,
        "u/cargo-many" => 7,
        "o/healthy" => 0,
        // A lockfile declares nothing.
        r if r.starts_with("o/link-") && r.ends_with("-lock") => 0,
        r if r.starts_with("o/") => 1,
        _ => 0,
    }
}

/// The files of a case that leave a dependency for the build to name.
fn computed_files(repo: &str) -> u64 {
    match repo {
        "n/setup-computed"
        | "n/pipfile"
        | "n/setup-build"
        | "n/setup-compiled"
        | "n/py-dynamic"
        | "m/setup-kwargs"
        | "m/setup-kwargs-compiled"
        | "m/nuget-computed-id"
        | "c/gradle"
        | "p/gradle-script-plugin"
        | "u/cargo-virtual"
        | "l/workspace-gone"
        | "c/pom-child" => 1,
        r if r.starts_with("x/") => 1,
        _ => 0,
    }
}

/// `a` says that `n` manifests were not read, once, and is not complete;
/// with none it is complete.
fn assert_manifests(a: &Value, n: u64) {
    assert_direct(a, n, 0);
}

/// `a` says that `unread` manifests were not read and that `computed` files
/// leave a dependency to the build, each once with the files, and is
/// complete when there is neither.
fn assert_direct(a: &Value, unread: u64, computed: u64) {
    assert!(entries(a).is_empty(), "{a}");
    assert_eq!(a["ok"]["complete"], json!(unread + computed == 0), "{a}");
    for (reason, noun, n) in [
        ("manifest_not_read", "manifest(s)", unread),
        ("computed_dependency", "file(s)", computed),
    ] {
        let said: Vec<&Value> = a["ok"]["skipped"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|s| s["reason"] == json!(reason))
            .collect();
        assert_eq!(said.len(), usize::from(n > 0), "{reason}: {a}");
        let Some(said) = said.first() else { continue };
        assert_eq!(said["count"], json!(n), "{a}");
        let hint = said["suggested"]["hint"].as_str().unwrap();
        assert!(hint.starts_with(&format!("{n} {noun} (")), "{hint}");
        // The files, as `repo@ref:path`, and how many are not named.
        let (_, named) = hint
            .rsplit_once("files: ")
            .or(hint.rsplit_once("search_code: "))
            .unwrap();
        let (named, more) = match named.rsplit_once(" and ") {
            Some((f, m)) => (f, m.strip_suffix(" more").unwrap().parse().unwrap()),
            None => (named, 0),
        };
        assert_eq!(named.split(", ").count() as u64 + more, n, "{hint}");
        assert!(
            named
                .split(", ")
                .all(|f| f.contains('@') && f.contains(':')),
            "{hint}"
        );
        assert!(
            a["text"].as_str().unwrap().contains(reason),
            "the text says it too: {a}"
        );
    }
}

/// The calls that answer from direct declarations, about `c` or `repo`.
fn direct(repo: &str, c: &str) -> [(&'static str, Value); 6] {
    [
        ("lf_deps_dependents", json!({"coordinate": c})),
        ("lf_deps_dependencies", json!({"repo": repo})),
        ("lf_deps_publishes", json!({"repo": repo})),
        ("lf_deps_resolve", json!({"coordinate": c})),
        ("lf_deps_build_facts", json!({"repo": repo})),
        (
            "lf_deps_resolved_versions",
            json!({"coordinate": c, "include_lock_only": false}),
        ),
    ]
}

/// A manifest that was not read has no rows, direct ones included, so an
/// answer over it is short whatever was asked. The other cases, healthy or
/// without a lockfile, are complete.
#[test]
fn a_direct_answer_says_which_manifests_were_not_read() {
    for (repo, c, ..) in CASES {
        let core = restricted("u", &[&format!("{repo}@refs/heads/main")], Arm::Deps);
        for (tool, args) in direct(repo, c) {
            let a = answer(&core, "u", tool, &args);
            eprintln!("{repo} {tool}: {a}");
            // A coordinate of another ecosystem has nothing to do with it.
            let other = *repo == "s/gitmodules-broken" && args.get("coordinate").is_some();
            let unread = if other { 0 } else { broken_manifests(repo) };
            // What a repository publishes does not rest on what it uses; the
            // number of its dependents does, when it publishes anything.
            let results = &a["ok"]["results"]["results"];
            let none = tool == "lf_deps_publishes" && results == &json!([]);
            if none && *repo == "x/setup-name" {
                // It may publish a package under a name nobody knows.
                assert!(a.to_string().contains("computed_name"), "{a}");
                continue;
            }
            assert_direct(&a, unread, if none { 0 } else { computed_files(repo) });
        }
        // Who depends on it rests on the same files as the number of those that do.
        let [impact, publishes] = ["lf_deps_impact", "lf_deps_publishes"]
            .map(|tool| answer(&core, "u", tool, &json!({"repo": repo})));
        for k in ["complete", "skipped"] {
            assert_eq!(impact["ok"][k], publishes["ok"][k], "{impact}");
        }
    }
}

/// An entry names the files, so that the question can be narrowed or the
/// file repaired: all of them while they are few, else the first ones and
/// how many more. One repository and ref is the entry's scope too.
#[test]
fn an_entry_names_the_files_that_were_not_read() {
    let core = restricted("u", &["u/*", "n/go-none"], Arm::Deps);
    let entry = |c: &str| {
        let a = answer(&core, "u", "lf_deps_dependents", &json!({"coordinate": c}));
        let e = a["ok"]["skipped"][0].clone();
        (
            e["scope"].clone(),
            e["suggested"]["hint"].as_str().unwrap().to_string(),
            a,
        )
    };
    let (scope, hint, _) = entry("npm:left");
    assert!(
        hint.ends_with(": n/go-none@side:package.json, u/npm-broken@main:package.json"),
        "{hint}"
    );
    assert_eq!(scope, Value::Null);
    let (scope, hint, _) = entry("pypi:left");
    assert!(
        hint.ends_with(": u/py-broken@main:pyproject.toml, u/py-line@main:requirements.txt"),
        "{hint}"
    );
    assert_eq!(scope, Value::Null);
    let (scope, hint, _) = entry("maven:org.ex:left");
    assert!(hint.contains("u/pom-broken@main:pom.xml"), "{hint}");
    assert_eq!(scope, Value::Null);

    let core = restricted("u", &["u/cargo-many"], Arm::Deps);
    let a = answer(
        &core,
        "u",
        "lf_deps_dependents",
        &json!({"coordinate": "cargo:left"}),
    );
    assert_manifests(&a, 7);
    let e = &a["ok"]["skipped"][0];
    assert_eq!(
        e["scope"],
        json!({"repo": "u/cargo-many", "ref": "refs/heads/main"})
    );
    let hint = e["suggested"]["hint"].as_str().unwrap();
    assert!(hint.len() < 2048 && hint.ends_with(" more"), "{hint}");
    // A line break in a path does not start a line of the answer.
    assert!(
        hint.contains("u/cargo-many@main:a\\nsnapshot: x/Cargo.toml"),
        "{hint}"
    );
    assert!(
        !a["text"].as_str().unwrap().contains("\nsnapshot: x"),
        "{a}"
    );
}

/// A link is named by its own path, never by where it leads, and a path that
/// is not UTF-8 is named with that byte escaped. A module is asked about by
/// the name the entry gives.
#[test]
fn a_link_and_an_odd_path_are_named_without_a_target() {
    let core = restricted("u", &["o/*"], Arm::Deps);
    let ask = |tool: &str, a: Value| answer(&core, "u", tool, &a);
    let a = ask("lf_deps_dependents", json!({"coordinate": "npm:left"}));
    assert_manifests(&a, 5);
    let hint = a["ok"]["skipped"][0]["suggested"]["hint"].as_str().unwrap();
    assert!(
        hint.ends_with(
            ": o/bytes-npm@main:package.json, o/healthy@side:a\\377/package.json, \
             o/healthy@side:web/package.json, o/link-npm@main:package.json, \
             o/path-npm@main:a\\377/package.json"
        ),
        "{hint}"
    );
    for (repo, c, ..) in CASES.iter().filter(|(r, ..)| r.starts_with("o/")) {
        for (tool, args) in direct(repo, c).into_iter().chain(asking(repo, c)) {
            let a = ask(tool, args).to_string();
            assert!(!a.contains("secret-target"), "{a}");
        }
    }
    for (module, n) in [("a\\377", 1), ("a\\377/package.json", 1), ("b", 0)] {
        let args = json!({"repo": "o/path-npm", "module": module});
        assert_manifests(&ask("lf_deps_build_facts", args), n);
    }
    let graph = std::fs::read(&fixture().full.graph).unwrap();
    let target = b"secret-target";
    assert!(!graph.windows(target.len()).any(|w| w == target));
}

/// Only the manifests the question covers count.
#[test]
fn unread_manifests_count_in_the_scope_of_the_question() {
    let core = restricted("u", &["u/*", "n/go"], Arm::Deps);
    let ask = |tool: &str, a: Value| answer(&core, "u", tool, &a);
    // By ecosystem, over every visible repository.
    for (c, n, computed) in [
        ("npm:left", 1, 0),
        ("cargo:left", 8, 1),
        ("nuget:left", 6, 0),
        ("go:x.y/z", 0, 0),
    ] {
        for tool in ["lf_deps_dependents", "lf_deps_resolve"] {
            assert_direct(&ask(tool, json!({"coordinate": c})), n, computed);
        }
    }
    // Test and example folders, on request.
    let wide = json!({"coordinate": "npm:left", "include_nonprimary": true});
    assert_manifests(&ask("lf_deps_dependents", wide), 2);
    // A repository's own list is not short because of another one's; the
    // number of its dependents is.
    assert_manifests(
        &ask("lf_deps_dependencies", json!({"repo": "u/npm-empty"})),
        0,
    );
    assert_manifests(&ask("lf_deps_publishes", json!({"repo": "u/npm-empty"})), 1);
    // One module, and one ecosystem.
    let facts = |extra: Value| {
        let mut a = json!({"repo": "u/nuget-one-broken"});
        for (k, v) in extra.as_object().unwrap() {
            a[k] = v.clone();
        }
        ask("lf_deps_build_facts", a)
    };
    assert_manifests(&facts(json!({"module": "A"})), 0);
    assert_manifests(&facts(json!({"module": "B"})), 1);
    assert_manifests(&facts(json!({"module": "B/B.csproj"})), 1);
    assert_manifests(&facts(json!({"coordinate": "npm:left"})), 0);
    // A call that asks for indirect packages has them in its own entry.
    for (tool, args) in [
        ("lf_deps_dependents", json!({"coordinate": "npm:left"})),
        ("lf_deps_dependencies", json!({"repo": "u/npm-broken"})),
    ] {
        let mut args = args;
        args["include_transitive"] = json!(true);
        let a = ask(tool, args);
        assert_eq!(entries(&a).len(), 1, "{a}");
        assert!(!a.to_string().contains("manifest_not_read"), "{a}");
    }
    // The frozen arms answer as they always did.
    let old = restricted("u", &["u/npm-broken"], Arm::Deps1);
    for (tool, args) in direct("u/npm-broken", "npm:left") {
        assert_complete(&answer(&old, "u", tool, &args));
    }
}

/// A `.gitmodules` that does not parse has no pins, and is not a matter of
/// indirect packages: both kinds of call say it.
#[test]
fn a_broken_gitmodules_is_disclosed() {
    let core = restricted("u", &["s/gitmodules-broken"], Arm::Deps);
    for asked in [false, true] {
        for (tool, args) in [
            (
                "lf_deps_dependents",
                json!({"coordinate": "git-submodule:h.invalid/x/y", "include_transitive": asked}),
            ),
            (
                "lf_deps_dependencies",
                json!({"repo": "s/gitmodules-broken", "include_transitive": asked}),
            ),
        ] {
            assert_manifests(&answer(&core, "u", tool, &args), 1);
        }
    }
}

/// A direct row does not settle the question: the same package can be
/// locked a second time, below another one.
#[test]
fn a_found_row_does_not_hide_the_gap() {
    let core = restricted("u", &["n/npm@refs/heads/main"], Arm::Deps);
    for (tool, args) in asking("n/npm", "npm:left") {
        let a = answer(&core, "u", tool, &args);
        assert_eq!(a["ok"]["results"]["total"], json!(1), "{a}");
        assert_disclosed(&a, 1, 1);
    }
}

/// The ecosystem asked about decides, not what else the caller sees.
#[test]
fn another_ecosystem_does_not_disturb_an_answer() {
    let core = restricted("u", &["n/*"], Arm::Deps);
    for (tool, args) in asking("n/multi", "go:example.com/deep") {
        // go-old and go-work are the caller's own Go gaps; the repo asked
        // about has none.
        let a = answer(&core, "u", tool, &args);
        if tool == "lf_deps_build_facts" {
            assert_complete(&a);
        } else {
            assert_disclosed(&a, 2, 0);
        }
    }
    let core = restricted("u", &["n/multi", "n/npm", "n/cargo", "n/maven"], Arm::Deps);
    for (tool, args) in asking("n/multi", "go:example.com/deep") {
        assert_complete(&answer(&core, "u", tool, &args));
    }
}

/// `lf_deps_build_facts` counts the modules its filters keep.
#[test]
fn build_facts_counts_the_modules_it_lists() {
    let core = restricted("u", &["n/multi"], Arm::Deps);
    let ask = |extra: Value| {
        let mut a = json!({"repo": "n/multi", "include_lock_only": true});
        for (k, v) in extra.as_object().unwrap() {
            a[k] = v.clone();
        }
        answer(&core, "u", "lf_deps_build_facts", &a)
    };
    // Two npm modules and one Cargo; the example module is left out.
    let a = ask(json!({}));
    assert_disclosed(&a, 3, 2);
    let hint = entries(&a)[0]["suggested"]["hint"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(hint.contains("cargo 1, npm 2"), "{hint}");
    assert_eq!(
        entries(&a)[0]["scope"],
        json!({"repo": "n/multi", "ref": "refs/heads/main"})
    );
    assert_disclosed(&ask(json!({"include_nonprimary": true})), 4, 2);
    assert_disclosed(&ask(json!({"module": "web"})), 1, 0);
    assert_disclosed(&ask(json!({"module": "examples/x/package.json"})), 1, 0);
    assert_complete(&ask(json!({"module": "go/go.mod"})));
    assert_disclosed(&ask(json!({"coordinate": "cargo:deep"})), 1, 1);
}

/// `lf_deps_resolved_versions` counts the refs it was asked about.
#[test]
fn resolved_versions_counts_the_refs_in_scope() {
    let core = restricted("u", &["n/npm"], Arm::Deps);
    let ask = |a: Value| answer(&core, "u", "lf_deps_resolved_versions", &a);
    assert_disclosed(&ask(json!({"coordinate": "npm:deep"})), 1, 1);
    assert_disclosed(
        &ask(json!({"coordinate": "npm:deep", "refs": ["refs/heads/*"]})),
        3,
        1,
    );
}

/// A graph with no build facts cannot say that a go.mod
/// or a Gradle lockfile is whole, so it does not.
#[test]
fn a_graph_without_build_facts_fails_closed() {
    let f = fixture();
    let old = f.dir.join("old.db");
    std::fs::copy(&f.full.graph, &old).unwrap();
    let conn = rusqlite::Connection::open(&old).unwrap();
    let bf: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE 'bf\\_%' ESCAPE '\\'")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(!bf.is_empty());
    for t in bf {
        conn.execute_batch(&format!("DROP TABLE {t};")).unwrap();
    }
    conn.execute_batch("DELETE FROM meta WHERE key = 'bf_resolver_version';")
        .unwrap();
    drop(conn);
    for (repo, c, want) in [
        ("n/npm", "npm:deep", Some((1, 1))),
        ("n/go", "go:example.com/deep", Some((1, 0))),
        ("n/gradle-locked", "maven:org.ex:deep", Some((1, 0))),
        ("n/uv", "pypi:deep", None),
    ] {
        let rule = format!("{repo}@refs/heads/main");
        let vis =
            RefSetVisibility::from_rules([("u", &[rule.as_str()][..])], ManualClock::fixed().now())
                .unwrap();
        let core = core_on(&f.full, &old, Arc::new(vis), Arm::Deps);
        for (tool, args) in asking(repo, c) {
            let a = answer(&core, "u", tool, &args);
            // Whatever it holds, it has to be rebuilt.
            assert_eq!(a["ok"]["complete"], json!(false), "{a}");
            assert!(a["text"].as_str().unwrap().contains("dep_graph_outdated"));
            match want {
                Some((m, l)) => assert_disclosed(&a, m, l),
                // Its indirect packages are read; the build facts are missing.
                None => {
                    assert!(entries(&a).is_empty(), "{a}");
                    let skipped = a["ok"]["skipped"].as_array().unwrap();
                    let of = |r: &str| skipped.iter().filter(|s| s["reason"] == *r).count();
                    assert_eq!(of("build_facts_not_computed"), 1, "{a}");
                    assert_eq!(of("dep_graph_outdated"), 1, "{a}");
                    assert_eq!(skipped.len(), 2, "{a}");
                }
            }
        }
    }
}

/// Two readers look at a Gradle script: the parser's rows and the build
/// facts. A declaration only one of them has, and that is not locked, is
/// enough to say the lockfile is not whole.
#[test]
fn a_gradle_declaration_only_one_reader_has_is_disclosed() {
    let f = fixture();
    for (file, edit) in [
        ("facts-only.db", "DELETE FROM dependency"),
        ("rows-only.db", "UPDATE bf_fact SET notes = '[]'"),
    ] {
        let one = f.dir.join(file);
        std::fs::copy(&f.full.graph, &one).unwrap();
        let conn = rusqlite::Connection::open(&one).unwrap();
        let sql = format!(
            "{edit} WHERE name = 'org.ex:tool' AND snapshot_id =
                (SELECT id FROM snapshot WHERE repo_id = 'n/gradle-part')"
        );
        assert_eq!(conn.execute(&sql, []).unwrap(), 1, "{file}");
        drop(conn);
        let rules: &[&str] = &["n/gradle-part"];
        let vis = RefSetVisibility::from_rules([("u", rules)], ManualClock::fixed().now()).unwrap();
        let core = core_on(&f.full, &one, Arc::new(vis), Arm::Deps);
        for (tool, args) in asking("n/gradle-part", "maven:org.ex:deep") {
            assert_disclosed(&answer(&core, "u", tool, &args), 1, 0);
        }
    }
}

/// The count itself drops what the caller does not see, also when a tool
/// names it: the tools pass visible refs only, and this does not rest on
/// that. Hidden is what a graph without it gives.
#[test]
fn a_hidden_ref_that_is_asked_for_counts_as_absent() {
    use lanternfish_deps::facts::indirect::{Query, unread};
    use lanternfish_deps::facts::manifests;
    use lanternfish_deps::query::Visible;
    let f = fixture();
    let absent = f.dir.join("absent.db");
    build_graph(&restrict(&f.m, bob_sees), &absent);
    let open = |p: &Path| rusqlite::Connection::open(p).unwrap();
    let (full, absent) = (open(&f.full.graph), open(&absent));
    let all: Vec<(String, String)> =
        f.m.repos
            .iter()
            .flat_map(|r| r.refs.iter().map(|x| (r.repo_id.clone(), x.name.clone())))
            .collect();
    let vis = Visible::Refs(
        all.iter()
            .filter(|(r, n)| bob_sees(r, n))
            .cloned()
            .collect(),
    );
    let mut hidden = 0;
    let singles = all.iter().map(|p| vec![p.clone()]);
    for asked in singles.chain([all.clone()]) {
        let refs = asked.iter().cloned().collect();
        let q = Query {
            refs: Some(&refs),
            include_nonprimary: true,
            ..Default::default()
        };
        let read = |conn: &rusqlite::Connection, vis: &Visible| {
            (
                unread(conn, &q, vis).unwrap(),
                manifests::unread(conn, &[q], vis).unwrap(),
                manifests::computed(conn, &[q], vis).unwrap(),
                manifests::parents(conn, &[q], vis).unwrap(),
                manifests::unnamed(conn, &[q], None, vis).unwrap(),
            )
        };
        let got = read(&full, &vis);
        assert_eq!(got, read(&absent, &Visible::All), "{asked:?}");
        if let [(r, n)] = asked.as_slice()
            && !bob_sees(r, n)
        {
            hidden += 1;
            assert_eq!(got, Default::default(), "{asked:?}");
            // It has something to hide.
            assert_ne!(read(&full, &Visible::All), got, "{asked:?}");
        }
    }
    assert_eq!(hidden, 28);
}

/// A file that gave no module is asked about by its path or its folder.
#[test]
fn build_facts_counts_the_unclaimed_files_it_covers() {
    let ask = |repo: &str, module: &str| {
        let core = restricted("u", &[repo], Arm::Deps);
        let a = json!({"repo": repo, "module": module, "include_lock_only": true});
        answer(&core, "u", "lf_deps_build_facts", &a)
    };
    for m in ["B", "B/", "B/B.csproj"] {
        assert_gap(&ask("u/nuget-one-broken", m), Unclaimed(1).gap());
    }
    assert_complete(&ask("u/nuget-one-broken", "A/App.csproj"));
    assert_gap(&ask("u/kotlin-js", "kotlin-js-store"), Unclaimed(1).gap());
    assert_complete(&ask("u/kotlin-js", "build.gradle"));
    // A broken example counts when it is asked about.
    assert_gap(&ask("u/npm-example", "examples/bad"), Unclaimed(1).gap());
    let core = restricted("u", &["u/npm-example"], Arm::Deps);
    let a = json!({"repo": "u/npm-example", "include_nonprimary": true, "include_lock_only": true});
    assert_gap(
        &answer(&core, "u", "lf_deps_build_facts", &a),
        Unclaimed(1).gap(),
    );
}

/// The frozen deps arms answer as they always did.
#[test]
fn frozen_arms_are_unchanged() {
    for arm in [Arm::Deps1, Arm::DepsWhere1, Arm::Deps1Verify] {
        let core = restricted("u", &["n/npm@refs/heads/main"], arm);
        for (tool, args) in asking("n/npm", "npm:deep") {
            assert_complete(&answer(&core, "u", tool, &args));
        }
    }
}

/// bob does not see sixteen repositories with unread indirect packages, nor
/// one branch of three repositories he does see.
const BOB: &[&str] = &[
    "n/*",
    "u/*",
    "p/*",
    "l/*",
    "s/*",
    "m/*",
    "h/*",
    "c/*",
    "o/*",
    "x/gradle-adds",
    "!o/link-npm",
    "!o/link-npm-lock",
    "!o/link-cargo-lock",
    "!o/link-poetry-lock",
    "!o/path-npm",
    "!o/bytes-npm",
    "!o/healthy@refs/heads/side",
    "!c/pom-parent",
    "!m/cargo-no-package",
    "!l/name-only-yarn",
    "!s/gitmodules-broken",
    "!u/npm-broken",
    "!u/cargo-lone",
    "!u/pom-broken",
    "!u/nuget-one-broken",
    "!p/edited",
    "!p/uv-workspace",
    "!n/yarn",
    "!n/cargo-nolock",
    "!n/maven",
    "!n/npm@refs/heads/side",
    "!n/go-none@refs/heads/side",
];
fn bob_sees(repo: &str, rf: &str) -> bool {
    if repo.starts_with("x/") {
        return repo == "x/gradle-adds";
    }
    !matches!(
        repo,
        "n/yarn"
            | "n/cargo-nolock"
            | "n/maven"
            | "m/cargo-no-package"
            | "c/pom-parent"
            | "l/name-only-yarn"
            | "s/gitmodules-broken"
            | "u/npm-broken"
            | "u/cargo-lone"
            | "u/pom-broken"
            | "u/nuget-one-broken"
            | "p/edited"
            | "p/uv-workspace"
            | "o/link-npm"
            | "o/link-npm-lock"
            | "o/link-cargo-lock"
            | "o/link-poetry-lock"
            | "o/path-npm"
            | "o/bytes-npm"
    ) && !(matches!(repo, "n/npm" | "n/go-none" | "o/healthy") && rf == "refs/heads/side")
}

fn normalize(answers: &[Value]) -> Vec<String> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    answers
        .iter()
        .map(|a| {
            let mut s = a.to_string();
            if let Some(t) = a["ok"]["snapshot"].as_str() {
                let n = seen.len();
                let i = *seen.entry(t.to_string()).or_insert(n);
                s = s.replace(t, &format!("<snapshot {i}>"));
            }
            s
        })
        .collect()
}

/// Hidden equals absent: every count and text a caller reads is the one a
/// graph of only what they see gives.
#[test]
fn hidden_repositories_and_refs_read_as_absent() {
    let f = fixture();
    let r_side = side(&restrict(&f.m, bob_sees), &f.dir, "bob");
    let a = restricted("bob", BOB, Arm::Deps);
    let r = core_on(
        &r_side,
        &r_side.graph,
        Arc::new(AllVisible::new(ManualClock::fixed().now())),
        Arm::Deps,
    );
    let mut calls: Vec<(&str, Value)> = Vec::new();
    for (repo, c, ..) in CASES {
        calls.extend(asking(repo, c));
        calls.push((
            "lf_deps_dependencies",
            json!({"repo": repo, "include_transitive": true, "include_nonprimary": true}),
        ));
        calls.extend(direct(repo, c));
        let every = json!({"coordinate": c.replace("deep", "left"), "range": ">=1.0"});
        calls.push((
            "verify_claims",
            json!({"claims": [{"repo": repo, "kind": "resolved_version_in_range", "subject": every}]}),
        ));
        let direct = json!({"coordinate": c.replace("deep", "left"), "range": ">=1.0",
                            "include_lock_only": false});
        let on = json!({"coordinate": format!("{}@>=9.0", c.replace("deep", "left"))});
        for (kind, subject) in [("resolved_version_in_range", direct), ("depends_on", on)] {
            calls.push((
                "verify_claims",
                json!({"claims": [{"repo": repo, "kind": kind, "subject": subject}]}),
            ));
        }
        for tool in ["lf_deps_impact", "lf_deps_publishes"] {
            calls.push((tool, json!({"repo": repo, "include_transitive": true})));
        }
        calls.push((
            "lf_deps_build_facts",
            json!({"repo": repo, "include_lock_only": true, "include_nonprimary": true}),
        ));
        calls.push((
            "lf_deps_resolved_versions",
            json!({"coordinate": c, "refs": ["refs/heads/*"], "include_nonprimary": true}),
        ));
    }
    let mut detailed = calls.clone();
    for (_, a) in &mut detailed {
        a["response_format"] = json!("detailed");
    }
    calls.extend(detailed);
    let run =
        |c: &Core| -> Vec<Value> { calls.iter().map(|(t, x)| answer(c, "bob", t, x)).collect() };
    let (on_a, on_r) = (run(&a), run(&r));
    for ((tool, args), (x, y)) in calls
        .iter()
        .zip(normalize(&on_a).iter().zip(&normalize(&on_r)))
    {
        assert_eq!(x, y, "{tool} {args}");
    }
    // The comparison is not of empty answers: bob's own gaps are counted,
    // the hidden ones are not.
    let npm = answer(
        &a,
        "bob",
        "lf_deps_dependents",
        &json!({"coordinate": "npm:deep", "include_transitive": true}),
    );
    let g = |locked, none, unclaimed| Gap {
        locked,
        none,
        unclaimed,
        partial: 0,
    };
    assert_gap(&npm, g(11, 3, 3));
    let direct = json!({"coordinate": "npm:left"});
    assert_direct(&answer(&a, "bob", "lf_deps_dependents", &direct), 0, 1);
    let nuget = json!({"coordinate": "nuget:left"});
    assert_direct(&answer(&a, "bob", "lf_deps_dependents", &nuget), 8, 1);
    // A caller who sees everything counts them all.
    let all = restricted(
        "alice",
        &[
            "n/*", "u/*", "p/*", "l/*", "s/*", "m/*", "h/*", "c/*", "o/*", "x/*",
        ],
        Arm::Deps,
    );
    assert_direct(&answer(&all, "alice", "lf_deps_dependents", &direct), 7, 2);
    assert_direct(&answer(&all, "alice", "lf_deps_dependents", &nuget), 9, 2);
    // Who may publish what an edge leads to, and which parent is known, are
    // said over the visible repositories too.
    let uses = json!({"repo": "n/pip-plain"});
    let reason = |c: &Core, who: &str, args: &Value, r: &str| -> bool {
        let a = answer(c, who, "lf_deps_dependencies", args);
        let said = a["ok"]["skipped"].as_array().unwrap();
        said.iter().any(|s| s["reason"] == json!(r))
    };
    assert!(reason(&all, "alice", &uses, "publisher_not_read"));
    let python = answer(&a, "bob", "lf_deps_dependencies", &uses);
    assert!(!python.to_string().contains("x/setup-name"), "{python}");
    let child = json!({"repo": "c/pom-child"});
    assert!(reason(&a, "bob", &child, "parent_not_read"));
    assert!(!reason(&all, "alice", &child, "parent_not_read"));
    // The parent that defines a property is hidden from bob: the child reads
    // the same for both.
    let pom = json!({"repo": "c/pom-child"});
    assert_direct(&answer(&a, "bob", "lf_deps_dependencies", &pom), 0, 1);
    assert_direct(&answer(&all, "alice", "lf_deps_dependencies", &pom), 0, 1);
    let npm = answer(
        &all,
        "alice",
        "lf_deps_dependents",
        &json!({"coordinate": "npm:deep", "include_transitive": true}),
    );
    assert_gap(&npm, g(13, 6, 11));
}

/// The live texts say what is not covered.
#[test]
fn the_tool_texts_say_what_is_not_covered() {
    let defs = lanternfish_server::deps::definitions();
    let text = |n: &str| {
        defs.iter()
            .find(|d| d["name"] == json!(n))
            .unwrap()
            .to_string()
    };
    for n in [
        "lf_deps_dependents",
        "lf_deps_dependencies",
        "lf_deps_build_facts",
        "lf_deps_resolved_versions",
    ] {
        assert!(text(n).contains("indirect_not_read"), "{n}");
    }
}

/// `lf_deps_dependencies` with `include_transitive` counts the modules of
/// the repository it lists, whatever their ecosystem.
#[test]
fn dependencies_counts_the_modules_of_the_repo() {
    for (repo, _, _, want) in CASES {
        let rule = format!("{repo}@refs/heads/main");
        let core = restricted("u", &[&rule], Arm::Deps);
        let ask = |a: Value| answer(&core, "u", "lf_deps_dependencies", &a);
        let a = ask(json!({"repo": repo, "include_transitive": true}));
        eprintln!("{repo}: {a}");
        match (*repo, *want) {
            // Its Cargo module too.
            ("n/multi", _) => assert_disclosed(&a, 3, 2),
            // Not a matter of indirect packages, and said all the same.
            ("s/gitmodules-broken", _) => assert_manifests(&a, 1),
            (_, Read | Nothing) => assert_complete(&a),
            (_, Built(names)) => assert_built(&a, names),
            _ => assert_gap(&a, want.gap()),
        }
        for plain in [
            json!({"repo": repo}),
            json!({"repo": repo, "include_transitive": false}),
        ] {
            assert_direct(&ask(plain), broken_manifests(repo), computed_files(repo));
        }
    }
    // Every ref of the repository the caller sees, and no other repository.
    let core = restricted("u", &["n/*"], Arm::Deps);
    let a = answer(
        &core,
        "u",
        "lf_deps_dependencies",
        &json!({"repo": "n/npm", "include_transitive": true}),
    );
    assert_disclosed(&a, 3, 1);
    let old = restricted("u", &["n/npm"], Arm::Deps1);
    let a = answer(
        &old,
        "u",
        "lf_deps_dependencies",
        &json!({"repo": "n/npm", "include_transitive": true}),
    );
    assert_complete(&a);
}

/// `lf_deps_impact` never counts indirect rows, for any ecosystem: a call
/// that asks for them is told so, and one that does not is unchanged.
#[test]
fn impact_says_that_indirect_rows_are_not_counted() {
    for repo in ["n/npm", "n/go", "n/npm-empty"] {
        let core = restricted("u", &[repo], Arm::Deps);
        let ask = |a: Value| answer(&core, "u", "lf_deps_impact", &a);
        let a = ask(json!({"repo": repo, "include_transitive": true}));
        assert_eq!(a["ok"]["complete"], json!(false), "{a}");
        let e: Vec<&Value> = a["ok"]["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["reason"] == json!("indirect_not_counted"))
            .collect();
        assert_eq!(e.len(), 1, "{a}");
        assert!(a["text"].as_str().unwrap().contains("indirect_not_counted"));
        let plain = ask(json!({"repo": repo}));
        assert_complete(&plain);
        assert!(!plain.to_string().contains("indirect_not_counted"));
        assert_eq!(a["ok"]["results"], plain["ok"]["results"]);
        assert_eq!(
            normalize(&[plain]),
            normalize(&[ask(json!({"repo": repo, "include_transitive": false}))])
        );
        let old = restricted("u", &[repo], Arm::Deps1);
        let args = json!({"repo": repo, "include_transitive": true});
        assert_complete(&answer(&old, "u", "lf_deps_impact", &args));
    }
    let defs = lanternfish_server::deps::definitions();
    let d = defs
        .iter()
        .find(|d| d["name"] == json!("lf_deps_impact"))
        .unwrap();
    let text = d["inputSchema"]["properties"]["include_transitive"]["description"]
        .as_str()
        .unwrap();
    assert!(text.contains("indirect_not_counted"), "{text}");
}

/// One claim of `verify_claims`: `(verdict, reason_code, reason)`.
fn verdict(arm: Arm, repo: &str, kind: &str, subject: Value) -> (String, String, String) {
    let rule = format!("{repo}@refs/heads/main");
    let core = restricted("u", &[&rule], arm);
    let args = json!({"claims": [{"repo": repo, "kind": kind, "subject": subject}]});
    let a = answer(&core, "u", "verify_claims", &args);
    let r = a["ok"]["results"][0].clone();
    let s = |k: &str| r[k].as_str().unwrap_or_else(|| panic!("{a}")).to_string();
    (s("verdict"), s("reason_code"), s("reason"))
}

fn assert_undecided(v: &(String, String, String)) {
    assert_eq!(
        (v.0.as_str(), v.1.as_str()),
        ("unverifiable", "model_incomplete"),
        "{v:?}"
    );
    assert!(v.2.contains("indirect"), "{v:?}");
    assert!(v.2.len() <= 160, "{v:?}");
}

/// A claim about every version of a package is not settled, either way,
/// when another version may sit among indirect packages that were not
/// read. A row that settles it alone still does.
#[test]
fn a_claim_over_every_version_waits_for_indirect_packages() {
    for (repo, c) in [("n/npm", "npm:left"), ("n/cargo", "cargo:left")] {
        let ask = |arm, range: &str, q: &str, lock_only: bool| {
            let s = json!({"coordinate": c, "range": range, "quantifier": q,
                           "include_lock_only": lock_only});
            verdict(arm, repo, "resolved_version_in_range", s)
        };
        assert_undecided(&ask(Arm::Deps, ">=1.0.0", "all", true));
        assert_undecided(&ask(Arm::Deps, ">=2.0.0", "any", true));
        assert_eq!(ask(Arm::Deps, ">=2.0.0", "all", true).1, "fact_outside");
        assert_eq!(ask(Arm::Deps, ">=1.0.0", "any", true).1, "fact_inside");
        // Direct dependencies only: read.
        assert_eq!(ask(Arm::Deps, ">=1.0.0", "all", false).1, "fact_inside");
        assert_eq!(ask(Arm::Deps, ">=2.0.0", "any", false).1, "fact_outside");
        // Frozen.
        assert_eq!(
            ask(Arm::Deps1Verify, ">=1.0.0", "all", true).1,
            "fact_inside"
        );
        assert_eq!(
            ask(Arm::Deps1Verify, ">=2.0.0", "any", true).1,
            "fact_outside"
        );
    }
    for (repo, c) in [("n/go", "go:example.com/deep"), ("n/uv", "pypi:deep")] {
        let s = |range: &str, q: &str| json!({"coordinate": c, "range": range, "quantifier": q});
        let kind = "resolved_version_in_range";
        assert_eq!(
            verdict(Arm::Deps, repo, kind, s(">=4", "all")).1,
            "fact_inside"
        );
        assert_eq!(
            verdict(Arm::Deps, repo, kind, s(">=5", "any")).1,
            "fact_outside"
        );
    }
}

/// `depends_on` at a version: the direct row is outside, an indirect one
/// may be inside.
#[test]
fn a_depends_on_claim_waits_for_indirect_packages() {
    for (repo, c) in [("n/npm", "npm:left"), ("n/cargo", "cargo:left")] {
        let ask = |arm, range: &str, via: &str| {
            let s = json!({"coordinate": format!("{c}@{range}"), "via": via});
            verdict(arm, repo, "depends_on", s)
        };
        assert_undecided(&ask(Arm::Deps, ">=2.0.0", "any"));
        assert_eq!(ask(Arm::Deps, ">=2.0.0", "direct").1, "fact_outside");
        assert_eq!(ask(Arm::Deps, ">=1.0.0", "any").1, "edge");
        assert_eq!(ask(Arm::Deps1Verify, ">=2.0.0", "any").1, "fact_outside");
    }
    let s = json!({"coordinate": "go:example.com/left@>=2", "via": "any"});
    assert_eq!(
        verdict(Arm::Deps, "n/go", "depends_on", s).1,
        "fact_outside"
    );
    // Whether it is declared does not rest on indirect packages.
    let s = json!({"coordinate": "npm:none", "via": "direct"});
    assert_eq!(
        verdict(Arm::Deps, "n/npm", "depends_on", s).1,
        "no_edge_complete"
    );
}

/// Dependency files no module came from may declare or lock another
/// version, so no claim over every version is settled over them, whether
/// or not it counts indirect packages. The module asked about alone is not
/// disturbed by them.
#[test]
fn a_claim_waits_for_files_that_gave_no_module() {
    let kind = "resolved_version_in_range";
    for repo in ["u/nuget-one-broken", "u/nuget-same-folder"] {
        for (range, q) in [("[1.0,)", "all"), ("[9.0,)", "any")] {
            for lock_only in [true, false] {
                let s = json!({"coordinate": "nuget:left", "range": range, "quantifier": q,
                               "include_lock_only": lock_only});
                let v = verdict(Arm::Deps, repo, kind, s.clone());
                assert_eq!(
                    (v.0.as_str(), v.1.as_str()),
                    ("unverifiable", "model_incomplete"),
                    "{repo} {s}: {v:?}"
                );
                assert!(v.2.len() <= 160, "{v:?}");
                assert_ne!(
                    verdict(Arm::Deps1Verify, repo, kind, s).1,
                    "model_incomplete"
                );
            }
        }
    }
    let one = |module: &str, range: &str, q: &str| {
        let s = json!({"coordinate": "nuget:left", "range": range, "quantifier": q,
                       "module": module});
        verdict(Arm::Deps, "u/nuget-one-broken", kind, s).1
    };
    for m in ["A/App.csproj", "A"] {
        assert_eq!(one(m, "[1.0,)", "all"), "fact_inside");
        assert_eq!(one(m, "[9.0,)", "any"), "fact_outside");
    }
    // A row that settles the claim alone still does.
    let s = json!({"coordinate": "nuget:left", "range": "[9.0,)"});
    let v = verdict(Arm::Deps, "u/nuget-one-broken", kind, s);
    assert_eq!(v.1, "fact_outside");
    for via in ["any", "direct"] {
        let s = json!({"coordinate": "nuget:left@[9.0,)", "via": via});
        let v = verdict(Arm::Deps, "u/nuget-one-broken", "depends_on", s);
        assert_eq!(v.1, "model_incomplete", "{via}: {v:?}");
    }
}

/// A lockfile or a requirements file that may not list every package does
/// not settle a claim either.
#[test]
fn a_claim_waits_for_files_that_may_not_list_every_package() {
    for (repo, c) in [
        ("p/edited", "pypi:left"),
        ("p/comment", "pypi:left"),
        ("p/uv-uncovered", "pypi:left"),
        ("p/poetry-uncovered", "pypi:left"),
        ("p/nuget-uncovered", "nuget:left"),
    ] {
        let range = |lo: &str| match c {
            "nuget:left" => format!("[{lo},)"),
            _ => format!(">={lo}"),
        };
        for (lo, q) in [("1.0", "all"), ("9.0", "any")] {
            let s = json!({"coordinate": c, "range": range(lo), "quantifier": q});
            let v = verdict(Arm::Deps, repo, "resolved_version_in_range", s);
            eprintln!("{repo} {lo} {q}");
            assert_undecided(&v);
        }
    }
}

/// `depends_on` with an exposure the direct row does not have: an indirect
/// copy may have it.
#[test]
fn a_depends_on_claim_with_an_exposure_waits_for_indirect_packages() {
    let ask = |arm, via: &str| {
        let s = json!({"coordinate": "npm:left", "via": via, "exposure": "runtime",
                       "scope": "all"});
        verdict(arm, "p/npm-peer", "depends_on", s)
    };
    assert_undecided(&ask(Arm::Deps, "any"));
    assert_eq!(ask(Arm::Deps, "direct").1, "exposure_mismatch");
    assert_eq!(ask(Arm::Deps1Verify, "any").1, "exposure_mismatch");
}

/// `exposes` with no declaring row: a consumer may still inherit the
/// package through another one.
#[test]
fn an_exposes_claim_waits_for_indirect_packages() {
    let ask = |arm, repo: &str, p: &str, d: &str| {
        verdict(
            arm,
            repo,
            "exposes",
            json!({"publication": p, "dependency": d}),
        )
    };
    assert_undecided(&ask(Arm::Deps, "n/npm", "npm:app", "npm:deep"));
    assert_undecided(&ask(Arm::Deps, "n/cargo", "cargo:app", "cargo:deep"));
    assert_eq!(
        ask(Arm::Deps1Verify, "n/npm", "npm:app", "npm:deep").1,
        "not_exposed"
    );
    let (p, d) = ("pypi:app", "pypi:none");
    let v = ask(Arm::Deps, "n/uv", p, d);
    assert_eq!(v.1, "not_exposed", "{v:?}");
}

/// No parser reads Bazel files (`bazel_not_read` in the graph crate), so
/// no text names Bazel as covered.
#[test]
fn the_texts_do_not_claim_bazel() {
    for d in lanternfish_server::deps::definitions() {
        assert!(!d.to_string().to_lowercase().contains("bazel"), "{d}");
    }
    let t = lanternfish_server::deps::DEPS_INSTRUCTIONS;
    assert!(t.contains("Bazel files are not read"), "{t}");
    assert_eq!(t.matches("Bazel").count(), 1, "{t}");
}

/// `lf_deps_publishes` counts the repositories that declare a coordinate,
/// never those with an indirect row only: a call that asks for them is
/// told so, and one that does not is unchanged.
#[test]
fn publishes_says_that_indirect_rows_are_not_counted() {
    for repo in ["n/npm", "n/go", "n/npm-empty"] {
        let core = restricted("u", &[repo], Arm::Deps);
        let ask = |a: Value| answer(&core, "u", "lf_deps_publishes", &a);
        let a = ask(json!({"repo": repo, "include_transitive": true}));
        assert_eq!(a["ok"]["complete"], json!(false), "{a}");
        let n = a["ok"]["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["reason"] == json!("indirect_not_counted"))
            .count();
        assert_eq!(n, 1, "{a}");
        assert!(a["text"].as_str().unwrap().contains("indirect_not_counted"));
        let plain = ask(json!({"repo": repo}));
        assert_complete(&plain);
        assert!(!plain.to_string().contains("indirect_not_counted"));
        assert_eq!(a["ok"]["results"], plain["ok"]["results"]);
        assert_eq!(
            normalize(&[plain]),
            normalize(&[ask(json!({"repo": repo, "include_transitive": false}))])
        );
        let old = restricted("u", &[repo], Arm::Deps1);
        let args = json!({"repo": repo, "include_transitive": true});
        assert_complete(&answer(&old, "u", "lf_deps_publishes", &args));
    }
    let defs = lanternfish_server::deps::definitions();
    let d = defs
        .iter()
        .find(|d| d["name"] == json!("lf_deps_publishes"))
        .unwrap();
    let text = d["inputSchema"]["properties"]["include_transitive"]["description"]
        .as_str()
        .unwrap();
    assert!(text.contains("indirect_not_counted"), "{text}");
}
