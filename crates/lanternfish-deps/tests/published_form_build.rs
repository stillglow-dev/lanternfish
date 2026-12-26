//! Gradle and NuGet published form end to end (design
//! `docs/design/agent-tools.md` §5.1, §5.2): verdicts and exposure through
//! `query::dependencies` for a restricted caller, and the NuGet
//! `DevelopmentDependency` leak pairs (a hidden development-dependency
//! publisher reads exactly as an absent one). All fixtures are synthetic.

use std::collections::HashSet;

use lanternfish_deps::jvm::JvmParser;
use lanternfish_deps::python_dotnet::PythonDotnetParser;
use lanternfish_deps::query::{self, EdgeOut, Filters, Visible};
use lanternfish_deps::{
    Corpus, EcosystemParser, FileKind, Limits, ParseInput, RepoMeta, SnapshotId, SnapshotResult,
    SourceFile, resolve, store,
};
use rusqlite::Connection;

const MAIN: &str = "refs/heads/main";

type RepoSpec<'a> = (&'a str, Vec<(&'a str, String)>);

fn snap(repo: &str) -> SnapshotId {
    SnapshotId {
        repo_id: repo.into(),
        ref_name: MAIN.into(),
        commit: format!("{:040}", repo.len()),
    }
}

fn graph(repos: &[RepoSpec<'_>]) -> Connection {
    let limits = Limits::DEFAULT;
    let mut corpus = Corpus::default();
    for (repo, files) in repos {
        let s = snap(repo);
        let fs: Vec<SourceFile> = files
            .iter()
            .enumerate()
            .map(|(i, (p, c))| SourceFile {
                path: (*p).into(),
                blob_oid: format!("{:040}", i + 7 * repo.len()),
                kind: FileKind::Manifest,
                bytes: c.as_bytes().to_vec(),
            })
            .collect();
        let input = ParseInput {
            snapshot: &s,
            files: &fs,
            gitlinks: &[],
            superproject_url: "",
            limits: &limits,
        };
        let s_facts = s.clone();
        let mut output = PythonDotnetParser.parse(&input);
        output.extend(JvmParser.parse(&input));
        corpus.repos.push(RepoMeta {
            repo_id: (*repo).into(),
            clone_url: format!("https://{repo}.git"),
            ref_commits: vec![s.commit.clone()],
            ref_names: vec![MAIN.into()],
            default_branch: MAIN.into(),
            history: Default::default(),
        });
        corpus.snapshots.push(SnapshotResult {
            snapshot: s,
            files_read: Default::default(),
            bytes_read: 0,
            output,
            facts: lanternfish_deps::facts::FactsInput::from_files(&s_facts, &fs, &limits),
        });
    }
    let resolved = resolve::resolve(&mut corpus);
    let mut conn = Connection::open_in_memory().unwrap();
    store::write_conn(&mut conn, &corpus, &resolved, &[("tier", "test".into())]).unwrap();
    conn
}

fn only(repos: &[&str]) -> Visible {
    Visible::Refs(
        repos
            .iter()
            .map(|r| ((*r).to_string(), MAIN.to_string()))
            .collect::<HashSet<_>>(),
    )
}

fn edge(conn: &Connection, repo: &str, coordinate: &str, vis: &Visible) -> EdgeOut {
    query::dependencies(conn, repo, &Filters::default(), vis)
        .unwrap()
        .results
        .into_iter()
        .find(|e| e.coordinate == coordinate)
        .unwrap_or_else(|| {
            panic!(
                "{repo} -> {coordinate}: {:?}",
                query::dependencies(conn, repo, &Filters::default(), vis)
                    .unwrap()
                    .results
                    .iter()
                    .map(|e| e.coordinate.clone())
                    .collect::<Vec<_>>()
            )
        })
}

/// What an agent sees of one edge.
fn seen(e: &EdgeOut) -> (Option<String>, Option<String>, Option<String>, String) {
    (
        e.published_form.clone(),
        e.published_how.clone(),
        e.published_why.clone(),
        e.exposure.clone(),
    )
}

fn s(x: &str) -> Option<String> {
    Some(x.to_string())
}

// ------------------------------------------------------------------ NuGet

const APP: &str = "example.test/app";
const LIB: &str = "example.test/lib";
const FORK: &str = "example.test/lib-fork";

fn app(extra: &str) -> RepoSpec<'static> {
    (
        APP,
        vec![(
            "src/App.Core/App.Core.csproj",
            format!(
                r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <TargetFramework>net8.0</TargetFramework>
    <PackageId>App.Core</PackageId>
    <Authors>example</Authors>
  </PropertyGroup>
  <ItemGroup>
    <PackageReference Include="Lib.A" Version="1.0.0" />
    <PackageReference Include="Lib.Rt" Version="1.0.0" ExcludeAssets="compile" />
    <PackageReference Include="Lib.Build" Version="1.0.0" IncludeAssets="build" PrivateAssets="none" />
    <PackageReference Include="Lib.Hidden" Version="1.0.0" PrivateAssets="compile;runtime;contentFiles;build;native;buildTransitive;buildMultitargeting;analyzers" />
    <PackageReference Include="External.Thing" Version="1.0.0" />
{extra}  </ItemGroup>
</Project>
"#
            ),
        )],
    )
}

fn lib(repo: &'static str, ids: &[&str], dev: bool) -> RepoSpec<'static> {
    let files = ids
        .iter()
        .map(|id| {
            let path: &'static str = Box::leak(format!("src/{id}/{id}.csproj").into_boxed_str());
            (
                path,
                format!(
                    r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <TargetFramework>netstandard2.0</TargetFramework>
    <PackageId>{id}</PackageId>
    <Authors>example</Authors>
    {}
  </PropertyGroup>
</Project>
"#,
                    if dev {
                        "<DevelopmentDependency>true</DevelopmentDependency>"
                    } else {
                        ""
                    }
                ),
            )
        })
        .collect();
    (repo, files)
}

const LIB_IDS: [&str; 4] = ["Lib.A", "Lib.Rt", "Lib.Build", "Lib.Hidden"];

#[test]
fn nuget_asset_rows_settle_over_a_visible_non_dev_publisher() {
    let g = graph(&[app(""), lib(LIB, &LIB_IDS, false)]);
    let vis = only(&[APP, LIB]);
    for v in [&Visible::All, &vis] {
        assert_eq!(
            seen(&edge(&g, APP, "nuget:lib.a", v)),
            (s("confirmed"), None, None, "transitive_compile".into())
        );
        assert_eq!(
            seen(&edge(&g, APP, "nuget:lib.rt", v)),
            (
                s("differs"),
                s("rescoped"),
                s("partial_assets"),
                "transitive_runtime".into()
            )
        );
        assert_eq!(
            seen(&edge(&g, APP, "nuget:lib.build", v)),
            (
                s("differs"),
                s("rescoped"),
                s("non_code_assets"),
                "not_transitive".into()
            )
        );
        // Nothing flows: dropped, whatever the target is.
        assert_eq!(
            seen(&edge(&g, APP, "nuget:lib.hidden", v)),
            (
                s("differs"),
                s("dropped"),
                s("private_assets_all"),
                "dropped".into()
            )
        );
        // An external package: whether it is a development dependency is
        // not known, so neither is its exposure.
        assert_eq!(
            seen(&edge(&g, APP, "nuget:external.thing", v)),
            (
                s("unchecked"),
                None,
                s("package_metadata_unknown"),
                "unknown".into()
            )
        );
    }
}

#[test]
fn nuget_dev_dependency_publisher_drops_the_reference() {
    let g = graph(&[app(""), lib(LIB, &LIB_IDS, true)]);
    assert_eq!(
        seen(&edge(&g, APP, "nuget:lib.a", &Visible::All)),
        (
            s("differs"),
            s("dropped"),
            s("development_dependency"),
            "dropped".into()
        )
    );
}

#[test]
fn nuget_hidden_dev_publisher_reads_as_absent() {
    let with = graph(&[app(""), lib(LIB, &LIB_IDS, true)]);
    let without = graph(&[app("")]);
    let vis = only(&[APP]);
    for c in ["nuget:lib.a", "nuget:lib.rt", "nuget:lib.build"] {
        let a = seen(&edge(&with, APP, c, &vis));
        assert_eq!(a, seen(&edge(&without, APP, c, &vis)), "{c}");
        assert_eq!(a.2, s("package_metadata_unknown"), "{c}");
    }
}

#[test]
fn nuget_hidden_dev_fork_next_to_a_visible_publisher_reads_as_absent() {
    let with_fork = graph(&[
        app(""),
        lib(LIB, &LIB_IDS, false),
        lib(FORK, &LIB_IDS, true),
    ]);
    let without = graph(&[app(""), lib(LIB, &LIB_IDS, false)]);
    let vis = only(&[APP, LIB]);
    for c in ["nuget:lib.a", "nuget:lib.rt", "nuget:lib.build"] {
        assert_eq!(
            seen(&edge(&with_fork, APP, c, &vis)),
            seen(&edge(&without, APP, c, &vis)),
            "{c}"
        );
    }
    assert_eq!(
        seen(&edge(&with_fork, APP, "nuget:lib.a", &vis)).0,
        s("confirmed")
    );
    // Seeing both: the publishers disagree, so it stays unknown.
    assert_eq!(
        seen(&edge(&with_fork, APP, "nuget:lib.a", &Visible::All)).2,
        s("package_metadata_unknown")
    );
}

#[test]
fn nuget_project_level_rules() {
    let packable_false = (
        APP,
        vec![(
            "src/App.Core/App.Core.csproj",
            r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup><TargetFramework>net8.0</TargetFramework><IsPackable>false</IsPackable></PropertyGroup>
  <ItemGroup><PackageReference Include="Lib.A" Version="1.0.0" /></ItemGroup>
</Project>
"#
            .to_string(),
        )],
    );
    let g = graph(&[packable_false, lib(LIB, &LIB_IDS, false)]);
    assert_eq!(
        seen(&edge(&g, APP, "nuget:lib.a", &Visible::All)),
        (
            s("unchecked"),
            None,
            s("not_published"),
            "not_published".into()
        )
    );
    // An application the graph gives no publication: no rule, never
    // `confirmed` for an artifact that may not exist.
    let exe = (
        APP,
        vec![(
            "src/App.Core/App.Core.csproj",
            r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup><TargetFramework>net8.0</TargetFramework><OutputType>Exe</OutputType></PropertyGroup>
  <ItemGroup><PackageReference Include="Lib.A" Version="1.0.0" /></ItemGroup>
</Project>
"#
            .to_string(),
        )],
    );
    let g = graph(&[exe, lib(LIB, &LIB_IDS, false)]);
    assert_eq!(
        seen(&edge(&g, APP, "nuget:lib.a", &Visible::All)),
        (s("unchecked"), None, s("not_computed"), "unknown".into())
    );
    // A TFM-conditioned reference is not in every dependency group: never
    // definite; its unconditioned sibling stays settled.
    let tfm = (
        APP,
        vec![(
            "src/App.Core/App.Core.csproj",
            r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup><TargetFrameworks>net8.0;netstandard2.0</TargetFrameworks><PackageId>App.Core</PackageId></PropertyGroup>
  <ItemGroup><PackageReference Include="Lib.A" Version="1.0.0" Condition="'$(TargetFramework)' == 'netstandard2.0'" /></ItemGroup>
  <ItemGroup><PackageReference Include="Lib.Rt" Version="1.0.0" /></ItemGroup>
</Project>
"#
            .to_string(),
        )],
    );
    let g = graph(&[tfm, lib(LIB, &LIB_IDS, false)]);
    assert_eq!(
        seen(&edge(&g, APP, "nuget:lib.a", &Visible::All)),
        (s("unchecked"), None, s("computed_config"), "unknown".into())
    );
    assert_eq!(
        seen(&edge(&g, APP, "nuget:lib.rt", &Visible::All)),
        (s("confirmed"), None, None, "transitive_compile".into())
    );
    let suppressed = (
        APP,
        vec![(
            "src/App.Core/App.Core.csproj",
            r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup><TargetFramework>net10.0</TargetFramework><PackageId>App.Core</PackageId><SuppressDependenciesWhenPacking>true</SuppressDependenciesWhenPacking></PropertyGroup>
  <ItemGroup><PackageReference Include="Lib.A" Version="1.0.0" /></ItemGroup>
</Project>
"#
            .to_string(),
        )],
    );
    let g = graph(&[suppressed, lib(LIB, &LIB_IDS, false)]);
    assert_eq!(
        seen(&edge(&g, APP, "nuget:lib.a", &Visible::All)).2,
        s("suppressed_dependencies")
    );
    // net10.0: a System.* reference may be pruned by the SDK.
    let pruned = (
        APP,
        vec![(
            "src/App.Core/App.Core.csproj",
            r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup><TargetFramework>net10.0</TargetFramework><PackageId>App.Core</PackageId></PropertyGroup>
  <ItemGroup><PackageReference Include="System.Text.Json" Version="9.0.0" /></ItemGroup>
</Project>
"#
            .to_string(),
        )],
    );
    let g = graph(&[pruned]);
    assert_eq!(
        seen(&edge(&g, APP, "nuget:system.text.json", &Visible::All)).2,
        s("package_pruning")
    );
}

/// `<NuspecFile>` makes `dotnet pack` take dependencies and
/// `developmentDependency` from the .nuspec: no rule-based verdict for the
/// project's references, and the project as a publisher is not known to be a
/// non-development dependency.
#[test]
fn nuget_nuspec_file_is_never_definite() {
    let with_nuspec = (
        APP,
        vec![(
            "src/A/A.csproj",
            r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup><TargetFramework>net8.0</TargetFramework><PackageId>A</PackageId><NuspecFile>A.nuspec</NuspecFile></PropertyGroup>
  <ItemGroup><PackageReference Include="Lib.A" Version="1.0.0" /></ItemGroup>
</Project>
"#
            .to_string(),
        )],
    );
    let g = graph(&[with_nuspec, lib(LIB, &LIB_IDS, false)]);
    assert_eq!(
        seen(&edge(&g, APP, "nuget:lib.a", &Visible::All)),
        (s("unchecked"), None, s("computed_config"), "unknown".into())
    );
    // A publisher packed from a nuspec: its developmentDependency is not
    // read, so the consumer's verdict stays unsettled.
    let mut nuspec_lib = lib(LIB, &LIB_IDS, false);
    for (_, c) in &mut nuspec_lib.1 {
        *c = c.replace(
            "<Authors>example</Authors>",
            "<Authors>example</Authors><NuspecFile>x.nuspec</NuspecFile>",
        );
    }
    let g = graph(&[app(""), nuspec_lib]);
    assert_eq!(
        seen(&edge(&g, APP, "nuget:lib.a", &Visible::All)).2,
        s("package_metadata_unknown")
    );
}

// ----------------------------------------------------------------- Gradle

const GLIB: &str = "example.test/glib";

fn glib(root: &str) -> RepoSpec<'static> {
    (
        GLIB,
        vec![
            ("settings.gradle.kts", "include(\":core\")\n".to_string()),
            ("build.gradle.kts", root.to_string()),
            (
                "core/build.gradle.kts",
                r#"plugins {
    `java-library`
    `maven-publish`
}
group = "org.glib"
dependencies {
    api("org.dep:api-dep:1.0")
    implementation("org.dep:impl-dep:1.0")
    compileOnly("org.dep:co-dep:1.0")
}
publishing {
    publications {
        create<MavenPublication>("maven") { from(components["java"]) }
    }
}
"#
                .to_string(),
            ),
        ],
    )
}

/// Every input is in the row's own snapshot: a restricted caller who sees
/// the repo gets the same definite verdicts, never `external_parent`.
#[test]
fn gradle_verdicts_reach_a_restricted_caller() {
    let g = graph(&[glib("allprojects { repositories { mavenCentral() } }\n")]);
    let vis = only(&[GLIB]);
    for v in [&Visible::All, &vis] {
        assert_eq!(
            seen(&edge(&g, GLIB, "maven:org.dep:api-dep", v)),
            (s("confirmed"), None, None, "transitive_compile".into())
        );
        assert_eq!(
            seen(&edge(&g, GLIB, "maven:org.dep:impl-dep", v)),
            (
                s("differs"),
                s("rescoped"),
                s("gradle_implementation_runtime"),
                "transitive_runtime".into()
            )
        );
        assert_eq!(
            seen(&edge(&g, GLIB, "maven:org.dep:co-dep", v)).3,
            "dropped"
        );
    }
    // Near-miss: a root block that applies a plugin to every subproject.
    let g = graph(&[glib("subprojects { apply(plugin = \"x.y\") }\n")]);
    assert_eq!(
        seen(&edge(&g, GLIB, "maven:org.dep:api-dep", &vis)),
        (
            s("unchecked"),
            None,
            s("convention_plugin"),
            "unknown".into()
        )
    );
}

fn glib_core(deps: &str, parent: Option<&str>) -> RepoSpec<'static> {
    let mut files = vec![
        (
            "settings.gradle.kts",
            if parent.is_some() {
                "include(\":libs:core\")\n".to_string()
            } else {
                "include(\":core\")\n".to_string()
            },
        ),
        ("build.gradle.kts", String::new()),
    ];
    let core = format!(
        r#"plugins {{
    `java-library`
    `maven-publish`
}}
group = "org.glib"
dependencies {{
{deps}}}
publishing {{
    publications {{
        create<MavenPublication>("maven") {{ from(components["java"]) }}
    }}
}}
"#
    );
    match parent {
        Some(p) => {
            files.push(("libs/build.gradle.kts", p.to_string()));
            files.push(("libs/core/build.gradle.kts", core));
        }
        None => files.push(("core/build.gradle.kts", core)),
    }
    (GLIB, files)
}

/// Gradle publishes the union of a coordinate's configurations: a
/// `compileOnly` row never hides an `api` or `runtimeOnly` row of the same
/// coordinate, and `api` + `implementation` is published in compile scope.
#[test]
fn gradle_union_of_configurations_is_published() {
    let g = graph(&[glib_core(
        "    api(\"org.dep:api-dep:1.0\")\n    compileOnly(\"org.dep:api-dep:1.0\")\n    \
         compileOnly(\"org.dep:x:1.0\")\n    runtimeOnly(\"org.dep:x:1.0\")\n    \
         implementation(\"org.dep:both:1.0\")\n    api(\"org.dep:both:1.0\")\n    \
         compileOnly(\"org.dep:co:1.0\")\n",
        None,
    )]);
    let vis = only(&[GLIB]);
    for v in [&Visible::All, &vis] {
        assert_eq!(
            seen(&edge(&g, GLIB, "maven:org.dep:api-dep", v)),
            (s("confirmed"), None, None, "transitive_compile".into())
        );
        assert_eq!(
            seen(&edge(&g, GLIB, "maven:org.dep:x", v)),
            (s("confirmed"), None, None, "transitive_runtime".into())
        );
        assert_eq!(
            seen(&edge(&g, GLIB, "maven:org.dep:both", v)),
            (s("confirmed"), None, None, "transitive_compile".into())
        );
        // A coordinate only in compileOnly stays dropped.
        assert_eq!(seen(&edge(&g, GLIB, "maven:org.dep:co", v)).3, "dropped");
    }
    // A conditional row next to a definite one: never definite.
    let g = graph(&[glib_core(
        "    compileOnly(\"org.dep:api-dep:1.0\")\n    if (System.getenv(\"X\") != null) {\n        \
         api(\"org.dep:api-dep:1.0\")\n    }\n",
        None,
    )]);
    assert_eq!(
        seen(&edge(&g, GLIB, "maven:org.dep:api-dep", &vis)),
        (s("unchecked"), None, s("computed_config"), "unknown".into())
    );
}

/// An intermediate parent project's cross-project block (not only the
/// root's) makes its children's verdicts unchecked.
#[test]
fn gradle_intermediate_parent_cross_project_block_is_unchecked() {
    let deps = "    api(\"org.dep:api-dep:1.0\")\n";
    let g = graph(&[glib_core(
        deps,
        Some(
            "subprojects {\n    apply(plugin = \"com.github.johnrengelman.shadow\")\n    \
             afterEvaluate { }\n}\n",
        ),
    )]);
    assert_eq!(
        seen(&edge(&g, GLIB, "maven:org.dep:api-dep", &Visible::All)),
        (
            s("unchecked"),
            None,
            s("convention_plugin"),
            "unknown".into()
        )
    );
    // A harmless parent (repositories, coordinates) keeps the verdict.
    let g = graph(&[glib_core(
        deps,
        Some("subprojects {\n    group = \"org.glib\"\n}\n"),
    )]);
    assert_eq!(
        seen(&edge(&g, GLIB, "maven:org.dep:api-dep", &Visible::All)).0,
        s("confirmed")
    );
    // A sibling's `project(":libs:core") { ... }` reaches it too.
    let mut spec = glib_core(deps, Some(""));
    spec.1[0].1 = "include(\":libs:core\", \":other\")\n".into();
    spec.1.push((
        "other/build.gradle.kts",
        "project(\":libs:core\") {\n    afterEvaluate { }\n}\n".into(),
    ));
    let g = graph(&[spec]);
    assert_eq!(
        seen(&edge(&g, GLIB, "maven:org.dep:api-dep", &Visible::All)).2,
        s("convention_plugin")
    );
}

/// Design §5.3: a `kotlin("x")` edge gains exactly one build fact, joined
/// to its graph row, so `resolved_versions` never lists it twice (as a
/// fact and as a `role: graph` row).
#[test]
fn kotlin_shorthand_fact_joins_its_graph_row() {
    let g = graph(&[(
        "example.test/kt",
        vec![(
            "build.gradle.kts",
            "plugins { kotlin(\"jvm\") version \"2.0.0\" }\ndependencies {\n    implementation(kotlin(\"stdlib\"))\n    implementation(kotlin(\"reflect\", \"1.9.0\"))\n}\n"
                .to_string(),
        )],
    )]);
    for name in [
        "org.jetbrains.kotlin:kotlin-stdlib",
        "org.jetbrains.kotlin:kotlin-reflect",
    ] {
        let (facts, joined): (i64, i64) = g
            .query_row(
                "SELECT count(*), count(dependency_id) FROM bf_fact WHERE name = ?1 AND role = 'direct'",
                [name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((facts, joined), (1, 1), "{name}");
        let rows: i64 = g
            .query_row(
                "SELECT count(*) FROM dependency WHERE name = ?1",
                [name],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 1, "{name}");
    }
}

/// A module that a cap left without any fact is named with that cap in its build
/// facts, and the command that lists versions says that its answer is cut short.
#[test]
fn a_module_without_a_fact_still_names_its_cap() {
    use lanternfish_deps::facts::serve::{FactFilters, build_facts};
    let pom = |id: &str, more: &str| {
        format!(
            "<project><groupId>g</groupId><artifactId>{id}</artifactId><version>1</version>{more}</project>"
        )
    };
    // More publishers of its parent than are read.
    let up = "<parent><groupId>g</groupId><artifactId>up</artifactId><version>1</version><relativePath/></parent>";
    let names: Vec<String> = (0..70).map(|i| format!("h/up{i:02}")).collect();
    let app = ("h/app", vec![("pom.xml", pom("app", up))]);
    let mut repos: Vec<RepoSpec<'_>> = vec![app];
    repos.extend(
        names
            .iter()
            .map(|n| (n.as_str(), vec![("pom.xml", pom("up", ""))])),
    );
    let dir = std::env::temp_dir().join(format!("lf-names-its-cap-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (name, repos, capped) in [("few", &repos[..2], false), ("many", &repos[..], true)] {
        let conn = graph(repos);
        let ff = FactFilters {
            module: None,
            coordinate: None,
            scopes: Vec::new(),
            include_lock_only: false,
            include_nonprimary: false,
            limit: 100,
        };
        let out = build_facts(&conn, "h/app", MAIN, &ff, &Visible::All).unwrap();
        assert!(out.results.is_empty(), "{name}: {out:?}");
        let said = format!("{:?}", out.module_reasons);
        assert_eq!(said.contains("tie_cap g:up:1"), capped, "{name}: {said}");
        let path = dir.join(format!("{name}.db"));
        conn.execute("VACUUM INTO ?1", [path.to_str().unwrap()])
            .unwrap();
        let ran = std::process::Command::new(env!("CARGO_BIN_EXE_lanternfish-deps"))
            .args(["query", "--db"])
            .arg(&path)
            .args(["resolved-versions", "maven:x:any"])
            .output()
            .unwrap();
        assert!(ran.status.success(), "{name}: {ran:?}");
        let out: serde_json::Value = serde_json::from_slice(&ran.stdout).unwrap();
        assert_eq!(out["complete"] == false, capped, "{name}: {out}");
        assert_eq!(out["cut_short"].is_array(), capped, "{name}: {out}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
