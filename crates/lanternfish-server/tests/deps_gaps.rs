//! A dependency answer never says `complete: true` when a declaration may
//! be missing from it.
//!
//! Each case is one small repository that declares `left` (or another
//! package) in a way that needs more than one plain manifest: a script that
//! is applied, code that adds a dependency, an import, a workspace member
//! that is not in the tree. The declaration either has its row, or every
//! direct answer over the repository says what was not read. The healthy
//! neighbours of these cases stay complete.

#[path = "support/fixture_dir.rs"]
mod fixture_dir;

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
use lanternfish_server::visibility::RefSetVisibility;
use serde_json::{Value, json};

/// `(path, content)`; a content that starts with [`LINK`] is a symbolic
/// link's target.
type Files = &'static [(&'static str, &'static str)];
const LINK: &str = "link:";

/// What the direct answers over a case must be.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Want {
    /// Incomplete, and `computed_dependency` names this file.
    Not(&'static str),
    /// The package has its row, and the answers are complete. Build facts
    /// have no value for it, and say so.
    Row,
    /// Nothing is missing: every answer is complete.
    Healthy,
}
use Want::{Healthy, Not, Row};

const SETTINGS: (&str, &str) = ("settings.gradle", "rootProject.name = 'app'\n");
const JAVA: &str = "plugins { id 'java' }\n";
const MORE: (&str, &str) = (
    "gradle/deps.gradle",
    "dependencies {\n    implementation 'org.ex:left:1.0'\n}\n",
);
const LEFT: &str = "maven:org.ex:left";
const NET: &str = "nuget:left";
const PROJITEMS: &str = r#"<Project><ItemGroup><PackageReference Include="Left" Version="1.0.0" /></ItemGroup></Project>"#;

macro_rules! gradle {
    ($repo:literal, $want:expr, $script:expr $(, $more:expr)*) => {
        ($repo, LEFT, &[SETTINGS, ("build.gradle", $script) $(, $more)*], $want)
    };
}
macro_rules! csproj {
    ($repo:literal, $want:expr, $body:expr $(, $more:expr)*) => {
        ($repo, NET, &[("App.csproj", concat!("<Project>", $body, "</Project>")) $(, $more)*], $want)
    };
}

const BUILD: Want = Not("build.gradle");

const CASES: &[(&str, &str, Files, Want)] = &[
    // --- Gradle: a script that is applied.
    gradle!(
        "a/plain",
        BUILD,
        "plugins { id 'java' }\napply from: 'gradle/deps.gradle'\n",
        MORE
    ),
    gradle!(
        "a/root-dir",
        BUILD,
        "apply plugin: 'java'\napply from: \"$rootDir/gradle/deps.gradle\"\n",
        MORE
    ),
    gradle!(
        "a/root-file",
        BUILD,
        "apply plugin: 'java'\napply from: rootProject.file('gradle/deps.gradle')\n",
        MORE
    ),
    gradle!(
        "a/variable",
        BUILD,
        "apply plugin: 'java'\ndef more = 'gradle/deps.gradle'\napply from: more\n",
        MORE
    ),
    gradle!(
        "a/url",
        BUILD,
        "apply plugin: 'java'\napply from: 'https://h.invalid/deps.gradle'\n"
    ),
    gradle!(
        "a/missing",
        BUILD,
        "apply plugin: 'java'\napply from: 'gone.gradle'\n"
    ),
    gradle!(
        "a/in-block",
        BUILD,
        "apply plugin: 'java'\nsubprojects {\n    apply from: rootProject.file('gradle/deps.gradle')\n}\n",
        MORE
    ),
    gradle!(
        "a/chain",
        BUILD,
        "apply plugin: 'java'\napply from: 'gradle/one.gradle'\n",
        (
            "gradle/one.gradle",
            "apply from: \"$rootDir/gradle/deps.gradle\"\n"
        ),
        MORE
    ),
    (
        "a/parent",
        LEFT,
        &[
            SETTINGS,
            (
                "svc/build.gradle",
                "apply plugin: 'java'\napply from: '../gradle/deps.gradle'\n",
            ),
            MORE,
        ],
        Not("svc/build.gradle"),
    ),
    (
        "a/kotlin",
        LEFT,
        &[
            ("settings.gradle.kts", "rootProject.name = \"app\"\n"),
            (
                "build.gradle.kts",
                "plugins { java }\napply(from = \"gradle/deps.gradle\")\n",
            ),
            MORE,
        ],
        Not("build.gradle.kts"),
    ),
    // A script that is read and declares nothing hides nothing.
    gradle!(
        "a/healthy",
        Healthy,
        "apply plugin: 'java'\napply from: \"$rootDir/gradle/versions.gradle\"\n",
        (
            "gradle/versions.gradle",
            "ext {\n    leftVersion = '1.0'\n}\ntasks.withType(JavaCompile) { options.encoding = 'UTF-8' }\n"
        )
    ),
    // --- Gradle: code that adds a dependency.
    gradle!(
        "b/add",
        BUILD,
        "plugins { id 'java' }\nproject.dependencies.add('implementation', 'org.ex:left:1.0')\n"
    ),
    gradle!(
        "b/add-loop",
        BUILD,
        "plugins { id 'java' }\n['org.ex:left:1.0'].each { project.dependencies.add('implementation', it) }\n"
    ),
    gradle!(
        "b/function",
        BUILD,
        "plugins { id 'java' }\ndef lib(n) { project.dependencies.add('implementation', n) }\nlib('org.ex:left:1.0')\n"
    ),
    gradle!(
        "b/configuration",
        BUILD,
        "plugins { id 'java' }\nconfigurations.implementation.dependencies.add(project.dependencies.create('org.ex:left:1.0'))\n"
    ),
    gradle!(
        "b/default-dependencies",
        BUILD,
        "plugins { id 'java' }\nconfigurations { tool { defaultDependencies { d -> d.add(make('org.ex:left:1.0')) } } }\n"
    ),
    gradle!(
        "b/in-block-helper",
        BUILD,
        "plugins { id 'java' }\ndependencies {\n    commonLibraries()\n}\n",
        (
            "buildSrc/src/main/groovy/Common.groovy",
            "class Common { static void commonLibraries(h) { h.add('implementation', 'org.ex:left:1.0') } }\n"
        )
    ),
    gradle!(
        "b/buildsrc-function",
        BUILD,
        "plugins { id 'java' }\naddCommon()\n",
        (
            "buildSrc/src/main/kotlin/Common.kt",
            "import org.gradle.api.Project\n\nfun Project.addCommon() {\n    dependencies.add(\"implementation\", \"org.ex:left:1.0\")\n}\n"
        )
    ),
    gradle!(
        "b/class-plugin",
        BUILD,
        "plugins {\n    id 'java'\n    id 'org.ex.conventions'\n}\n",
        (
            "buildSrc/src/main/kotlin/ConventionsPlugin.kt",
            "import org.gradle.api.*\n\nclass ConventionsPlugin : Plugin<Project> {\n    override fun apply(target: Project) {\n        target.dependencies.add(\"implementation\", \"org.ex:left:1.0\")\n    }\n}\n"
        )
    ),
    gradle!(
        "b/class-plugin-java",
        BUILD,
        "plugins {\n    id 'java'\n    id 'org.ex.conventions'\n}\n",
        (
            "buildSrc/src/main/java/org/ex/ConventionsPlugin.java",
            "package org.ex;\n\npublic class ConventionsPlugin implements Plugin<Project> {\n    public void apply(Project project) {\n        project.getDependencies().add(\"implementation\", \"org.ex:left:1.0\");\n    }\n}\n"
        )
    ),
    (
        "b/included-class-plugin",
        LEFT,
        &[
            (
                "settings.gradle",
                "pluginManagement { includeBuild('build-logic') }\nrootProject.name = 'app'\n",
            ),
            (
                "build.gradle",
                "plugins {\n    id 'org.ex.conventions'\n}\n",
            ),
            (
                "build-logic/build.gradle",
                "plugins { id 'java-gradle-plugin' }\n",
            ),
            (
                "build-logic/settings.gradle",
                "rootProject.name = 'build-logic'\n",
            ),
            (
                "build-logic/src/main/java/org/ex/ConventionsPlugin.java",
                "class ConventionsPlugin { void apply(Project project) { project.getDependencies().add(\"implementation\", \"org.ex:left:1.0\"); } }\n",
            ),
        ],
        BUILD,
    ),
    // The name of the included build says nothing; its plugin does.
    (
        "b/included-other-name",
        LEFT,
        &[
            (
                "settings.gradle",
                "pluginManagement { includeBuild('tooling') }\nrootProject.name = 'app'\n",
            ),
            (
                "build.gradle",
                "plugins {\n    id 'org.ex.conventions'\n}\n",
            ),
            (
                "tooling/build.gradle",
                "plugins { id 'java-gradle-plugin' }\n",
            ),
            ("tooling/settings.gradle", "rootProject.name = 'tooling'\n"),
            (
                "tooling/src/main/java/org/ex/ConventionsPlugin.java",
                "class ConventionsPlugin { void apply(Project project) { project.getDependencies().add(\"implementation\", \"org.ex:left:1.0\"); } }\n",
            ),
        ],
        BUILD,
    ),
    (
        "b/settings-classpath",
        LEFT,
        &[
            (
                "settings.gradle",
                "buildscript {\n    dependencies {\n        classpath 'org.ex:left:1.0'\n    }\n}\nrootProject.name = 'app'\n",
            ),
            ("build.gradle", JAVA),
        ],
        Not("settings.gradle"),
    ),
    (
        "b/settings-every-project",
        LEFT,
        &[
            (
                "settings.gradle",
                "rootProject.name = 'app'\ngradle.beforeProject { p ->\n    p.dependencies.add('implementation', 'org.ex:left:1.0')\n}\n",
            ),
            ("build.gradle", JAVA),
        ],
        Not("settings.gradle"),
    ),
    gradle!(
        "b/maven-bom",
        Row,
        "plugins {\n    id 'java'\n    id 'io.spring.dependency-management' version '1.1.0'\n}\ndependencyManagement {\n    imports {\n        mavenBom \"org.ex:left:1.0\"\n    }\n}\n"
    ),
    // Build logic that adds nothing, and `dependencies` that is only read.
    gradle!(
        "b/healthy",
        Healthy,
        "plugins { id 'java' }\ndependencies {\n    implementation 'org.ex:left:1.0'\n    implementation platform('org.ex:bom:1.0')\n}\ntasks.register('list') { doLast { println configurations.runtimeClasspath.files } }\n",
        (
            "buildSrc/src/main/kotlin/Versions.kt",
            "object Versions { const val left = \"1.0\" }\n"
        )
    ),
    // --- MSBuild.
    csproj!(
        "d/this-file-directory",
        Not("App.csproj"),
        r#"<Import Project="$(MSBuildThisFileDirectory)eng\$(Configuration).props"/>"#,
        ("eng/Release.props", PROJITEMS)
    ),
    csproj!(
        "d/toolset",
        Healthy,
        r#"<Import Project="$(MSBUILDTOOLSPATH)\Microsoft.CSharp.targets"/><Import Project="$(MSBuildExtensionsPath)\$(MSBuildToolsVersion)\Microsoft.Common.props" Condition="Exists('$(MSBuildExtensionsPath)\x')"/><Import Project="$(VSToolsPath)\WebApplications\Microsoft.WebApplication.targets"/>"#
    ),
    csproj!(
        "d/import-group",
        Row,
        r#"<ImportGroup><Import Project="eng\left.props"/></ImportGroup>"#,
        ("eng/left.props", PROJITEMS)
    ),
    csproj!(
        "d/conditional-remove",
        Row,
        r#"<ItemGroup><PackageReference Include="Left" Version="1.0.0"/></ItemGroup><ItemGroup Condition="'$(Configuration)' == 'Debug'"><PackageReference Remove="Left"/></ItemGroup>"#
    ),
];

fn git(dir: &Path, args: &[&str]) -> String {
    git_with(dir, args, b"")
}

fn git_with(dir: &Path, args: &[&str], input: &[u8]) -> String {
    let mut child = Command::new("git")
        .current_dir(dir)
        .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
        .args([
            "-c",
            "init.defaultBranch=main",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(["-c", "core.hooksPath=/dev/null"])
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

/// One repository with `files` on `main`. The files go to git's index only:
/// not every file system takes a link.
fn repo(root: &Path, id: &str, files: &[(&str, &str)]) -> RepoEntry {
    let name = id.replace('/', "_");
    let dir = root.join(&name);
    std::fs::create_dir_all(&dir).unwrap();
    git(&dir, &["init", "-q"]);
    let mut index = String::new();
    for (path, body) in files {
        let link = body.strip_prefix(LINK);
        let mode = if link.is_some() { "120000" } else { "100644" };
        let text = link.unwrap_or(body).as_bytes();
        let oid = git_with(&dir, &["hash-object", "-w", "--stdin"], text);
        index.push_str(&format!("{mode} {oid}\t{path}\0"));
    }
    git_with(
        &dir,
        &["update-index", "-z", "--add", "--index-info"],
        index.as_bytes(),
    );
    git(&dir, &["commit", "-qm", "main"]);
    git(&dir, &["config", "core.bare", "true"]);
    RepoEntry {
        repo_id: id.to_string(),
        host: "h".into(),
        clone_url: format!("https://h.invalid/{name}.git"),
        mirror_path: dir.join(".git"),
        hash_algo: HashAlgo::default(),
        default_branch: "refs/heads/main".into(),
        refs: vec![RefEntry {
            commit: git(&dir, &["rev-parse", "HEAD"]),
            root_tree: git(&dir, &["rev-parse", "HEAD^{tree}"]),
            name: "refs/heads/main".into(),
        }],
    }
}

struct Built {
    snap: Arc<dyn IndexSnapshot>,
    graph: PathBuf,
}

/// The index and the dependency graph of `repos`, as the build makes them.
fn build(dir: &Path, mut repos: Vec<RepoEntry>) -> Built {
    repos.sort_by(|a, b| a.repo_id.cmp(&b.repo_id));
    let m = Manifest {
        format_version: 1,
        tier: "gaps".into(),
        repos,
    };
    m.validate().unwrap();
    let index = dir.join("index");
    std::fs::create_dir_all(&index).unwrap();
    SpikeEngine::legacy_d2().index(&m, &index).unwrap();
    let owned = lanternfish_deps::default_parsers();
    let parsers: Vec<&dyn EcosystemParser> = owned.iter().map(|p| p.as_ref()).collect();
    let mut cache = ExtractCache::default();
    let mut corpus = lanternfish_deps::extract_corpus_with(
        &m,
        &[],
        &parsers,
        &Limits::DEFAULT,
        Some(&mut cache),
        |_| {},
    )
    .unwrap();
    let resolved = lanternfish_deps::resolve::resolve(&mut corpus);
    let graph = dir.join("graph.db");
    lanternfish_deps::store::write_with(&graph, &corpus, &resolved, &[], None).unwrap();
    Built {
        snap: Arc::new(SpikeSnapshot::open(&m, &index, 1).unwrap()),
        graph,
    }
}

/// `b` with the graph file `graph`, as a caller sees it who may read
/// `rules` only.
fn core_on(b: &Built, graph: &Path, rules: &[&str], arm: Arm) -> Core {
    let vis = RefSetVisibility::from_rules([("u", rules)], ManualClock::fixed().now()).unwrap();
    Core::with_config(
        Arc::new(StaticSource::new(b.snap.clone())),
        Arc::new(vis),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::new(arm, Some(DepsDb::open(graph).unwrap())).unwrap(),
            ..Default::default()
        },
    )
}

fn ask(core: &Core, tool: &str, args: Value) -> Value {
    match tools::call(core, &Principal::user("u"), tool, &args, CancelToken::new()) {
        Ok(o) => json!({"ok": o.structured, "text": o.text}),
        Err(e) => json!({"err": e.to_json()}),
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

/// The hint of the one `skipped[]` entry of `a` with this reason.
fn hint(a: &Value, reason: &str) -> Option<String> {
    let said: Vec<&Value> = a["ok"]["skipped"]
        .as_array()
        .unwrap_or_else(|| panic!("{a}"))
        .iter()
        .filter(|s| s["reason"] == json!(reason))
        .collect();
    assert!(said.len() < 2, "{a}");
    Some(said.first()?["suggested"]["hint"].as_str()?.to_string())
}

/// The reasons of the `skipped[]` entries of `a`; none when it is complete.
fn reasons(a: &Value) -> Vec<String> {
    let r: Vec<String> = a["ok"]["skipped"]
        .as_array()
        .unwrap_or_else(|| panic!("{a}"))
        .iter()
        .map(|s| s["reason"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(a["ok"]["complete"], json!(r.is_empty()), "{a}");
    r
}

/// The number of rows `lf_deps_dependents` has for `c`.
fn rows(a: &Value) -> u64 {
    a["ok"]["results"]["total"].as_u64().unwrap()
}

fn fixture() -> &'static Built {
    static F: OnceLock<Built> = OnceLock::new();
    F.get_or_init(|| {
        let dir = fixture_dir();
        let made = CASES
            .iter()
            .map(|(id, _, files, _)| repo(&dir, id, files))
            .collect();
        build(&dir, made)
    })
}

/// Every direct answer over the cases whose name starts with `group`.
fn check(group: &str) {
    let f = fixture();
    let mut wrong = Vec::new();
    for (repo, c, _, want) in CASES.iter().filter(|(r, ..)| r.starts_with(group)) {
        let core = core_on(f, &f.graph, &[repo], Arm::Deps);
        for (tool, args) in direct(repo, c) {
            let a = ask(&core, tool, args);
            let r = reasons(&a);
            let publishes = tool == "lf_deps_publishes";
            // What a repository publishes does not rest on what it uses; the
            // number of its dependents does, when it publishes anything.
            let alone = publishes && a["ok"]["results"]["results"] == json!([]);
            let ok = match *want {
                Not(_) if alone => r.is_empty(),
                Not(file) => {
                    r.iter().any(|x| x == "computed_dependency")
                        && hint(&a, "computed_dependency")
                            .is_some_and(|h| h.contains(&format!("{repo}@main:{file}")))
                }
                Row if tool == "lf_deps_build_facts" => r.is_empty() || r == ["build_fact_missing"],
                Row if tool == "lf_deps_dependents" => r.is_empty() && rows(&a) > 0,
                Row | Healthy => r.is_empty(),
            };
            if !ok {
                wrong.push(format!("{repo} {tool}: {r:?}, want {want:?}"));
            }
            assert!(!a.to_string().contains("secret-target"), "{a}");
        }
        // A call that asks for indirect packages does not hide it either.
        if matches!(want, Not(_)) {
            let args = json!({"coordinate": c, "include_transitive": true});
            if reasons(&ask(&core, "lf_deps_dependents", args)).is_empty() {
                wrong.push(format!("{repo}: complete with include_transitive"));
            }
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

#[test]
fn a_gradle_script_that_is_applied_is_not_taken_for_nothing() {
    check("a/");
}

#[test]
fn code_that_adds_a_gradle_dependency_is_disclosed() {
    check("b/");
}

#[test]
fn msbuild_imports_and_items_are_read_or_disclosed() {
    check("d/");
}
