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
/// The content of a submodule at a commit.
const SUBMODULE: &str = "submodule:";

/// What the direct answers over a case must be.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Want {
    /// Incomplete, and `computed_dependency` names this file.
    Not(&'static str),
    /// Incomplete, and `parent_not_read` names this file.
    Parent(&'static str),
    /// The package has its row, and the answers are complete. Build facts
    /// have no value for it, and say so.
    Row,
    /// As [`Row`], with a version that only the SDK in use knows: an answer
    /// about versions says so.
    OfSdk,
    /// Nothing is missing: every answer is complete.
    Healthy,
}
use Want::{Healthy, Not, OfSdk, Parent, Row};

const DYNAMIC: &str = "[project]\nname = \"app\"\ndynamic = [\"dependencies\"]\n";
const SETTINGS: (&str, &str) = ("settings.gradle", "rootProject.name = 'app'\n");
const JAVA: &str = "plugins { id 'java' }\n";
/// A script that applies a plugin which nothing that is read makes.
const OWN: &str = "plugins { id 'org.ex.own' }\n";
const PLUGINS: (&str, &str) = (
    "buildSrc/build.gradle",
    "plugins { id 'groovy-gradle-plugin' }\n",
);
/// A build that uses a plugin of an included one, and more.
macro_rules! gradle_included {
    ($repo:literal, $want:expr, $more:literal) => {
        (
            $repo,
            LEFT,
            &[
                ("settings.gradle", "includeBuild 'buildLogic'\n"),
                ("build.gradle", concat!("plugins { id 'conv' }\n", $more)),
                ("buildLogic/build.gradle", PLUGINS.1),
                ("buildLogic/src/main/groovy/conv.gradle", JAVA),
            ],
            $want,
        )
    };
}
const MORE: (&str, &str) = (
    "gradle/deps.gradle",
    "dependencies {\n    implementation 'org.ex:left:1.0'\n}\n",
);
const LEFT: &str = "maven:org.ex:left";
const NET: &str = "nuget:left";
const PROJITEMS: &str = r#"<Project><ItemGroup><PackageReference Include="Left" Version="1.0.0" /></ItemGroup></Project>"#;
const HIDDEN: &str = r#"<Project><Import Project="../.build/c.props"/></Project>"#;
const COMPUTED: &str = r#"<Project><ItemGroup><PackageReference Include="$([System.String]::Copy('Left'))" Version="1.0.0"/></ItemGroup></Project>"#;
const ALIASED: &str = r#"{"name": "app", "dependencies": {"other": "catalog:"}}"#;
const RUSH: &str = "{ // Rush\n \"pnpmVersion\": \"9.15.9\", \"projects\": [{\"packageName\": \"a\", \"projectFolder\": \"apps/a\"},] }";
const CARGO_A: &str =
    "[package]\nname = \"a\"\nversion = \"0.1.0\"\n\n[dependencies]\nleft = \"1\"\n";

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
macro_rules! sdk {
    ($repo:literal, $c:expr, $want:expr, $sdk:literal, $props:literal $(, $rest:literal)?) => {
        ($repo, $c, &[("App.csproj", concat!(
            "<Project Sdk=\"", $sdk, "\"><PropertyGroup>", $props, "</PropertyGroup>",
            $($rest,)? "</Project>"))], $want)
    };
}
macro_rules! pom {
    ($repo:literal, $c:expr, $want:expr, $body:expr $(, $more:expr)*) => {
        ($repo, $c, &[("pom.xml", concat!(
            "<project><groupId>org.ex</groupId><artifactId>app</artifactId><version>1</version>",
            $body, "</project>")) $(, $more)*], $want)
    };
}

const BUILD: Want = Not("build.gradle");
/// The build script of the project `svc`.
const SVC: Want = Not("svc/build.gradle");

/// A catalog with the plugin `my.left` as `my-left`.
const CATALOG: (&str, &str) = (
    "gradle/libs.versions.toml",
    "[plugins]\nmy-left = { id = \"my.left\" }\n",
);
/// `my.left` as a script: its rows are read where it is applied.
const LEFT_SCRIPT: (&str, &str) = (
    "buildSrc/src/main/kotlin/my.left.gradle.kts",
    "plugins { java }\ndependencies {\n    implementation(\"org.ex:left:1.0\")\n}\n",
);
/// `my.left` as a class: what it adds has no row.
const LEFT_CLASS: (&str, &str) = (
    "buildSrc/src/main/kotlin/LeftPlugin.kt",
    "import org.gradle.api.*\n\nclass LeftPlugin : Plugin<Project> {\n    override fun apply(target: Project) {\n        target.dependencies.add(\"implementation\", \"org.ex:left:1.0\")\n    }\n}\n",
);
/// The build script that gives [`LEFT_CLASS`] its id.
const LEFT_ID: (&str, &str) = (
    "buildSrc/build.gradle.kts",
    "plugins { `kotlin-dsl` }\ngradlePlugin {\n    plugins {\n        register(\"left\") {\n            id = libs.plugins.my.left.get().pluginId\n            implementationClass = \"LeftPlugin\"\n        }\n    }\n}\n",
);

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
    // The same on one line, where no statement starts.
    gradle!(
        "b/each-on-one-line",
        BUILD,
        "plugins { id 'java' }\ndependencies {\n    ['org.ex:left:1.0'].each { d -> implementation d }\n}\n"
    ),
    gradle!(
        "b/collect",
        BUILD,
        "plugins { id 'java' }\ndependencies {\n    ['org.ex:left:1.0'].collect { d -> implementation d }\n}\n"
    ),
    gradle!(
        "b/for-on-one-line",
        BUILD,
        "plugins { id 'java' }\ndependencies {\n    for (d in ['org.ex:left:1.0']) implementation(d)\n}\n"
    ),
    (
        "b/on-each",
        LEFT,
        &[
            ("settings.gradle.kts", "rootProject.name = \"app\"\n"),
            (
                "build.gradle.kts",
                "plugins { java }\ndependencies {\n    listOf(\"org.ex:left:1.0\").onEach { d -> implementation(d) }\n}\n",
            ),
        ],
        Not("build.gradle.kts"),
    ),
    // The value of a variable that a loop or a second assignment changes.
    gradle!(
        "b/loop-variable",
        BUILD,
        "plugins { id 'java' }\nexternal.each { name ->\n    dependencies {\n        implementation \"org.ex:$name:1.0\"\n    }\n}\n",
        ("gradle.properties", "name=right\n")
    ),
    gradle!(
        "b/two-values",
        BUILD,
        "plugins { id 'java' }\ndef n = 'left'\ndependencies {\n    implementation \"org.ex:$n:1.0\"\n}\nn = 'right'\n"
    ),
    gradle!(
        "b/detached",
        BUILD,
        "plugins { id 'java' }\ndef tool = configurations.detachedConfiguration(dependencies.create('org.ex:left:1.0'))\n"
    ),
    // The id of the plugin is put together, so no script says that it is
    // `org.ex.left`.
    gradle!(
        "b/registered-computed-id",
        BUILD,
        "plugins { id 'org.ex.left' }\n",
        (
            "buildSrc/build.gradle",
            "plugins { id 'java-gradle-plugin' }\ngradlePlugin {\n    plugins {\n        left {\n            id = \"$group.left\"\n            implementationClass = 'LeftPlugin'\n        }\n    }\n}\n"
        ),
        LEFT_CLASS
    ),
    (
        "b/registered-computed-elsewhere",
        LEFT,
        &[
            ("settings.gradle", "includeBuild('tooling')\n"),
            ("build.gradle", "plugins { id 'org.ex.left' }\n"),
            (
                "tooling/build.gradle",
                "plugins { id 'java-gradle-plugin' }\ngradlePlugin { plugins { left { id = \"$group.left\"; implementationClass = 'org.ex.Left' } } }\n",
            ),
        ],
        BUILD,
    ),
    // The build file has another name.
    (
        "b/build-file-name",
        LEFT,
        &[
            (
                "settings.gradle",
                "rootProject.name = 'app'\nrootProject.buildFileName = 'left.gradle'\n",
            ),
            (
                "left.gradle",
                "apply plugin: 'java'\ndependencies {\n    implementation 'org.ex:left:1.0'\n}\n",
            ),
        ],
        Not("settings.gradle"),
    ),
    (
        "b/build-file-of-the-project",
        LEFT,
        &[
            (
                "settings.gradle",
                "include ':svc'\nrootProject.children.each { p -> p.buildFileName = \"${p.name}.gradle\" }\n",
            ),
            (
                "svc/svc.gradle",
                "apply plugin: 'java'\ndependencies {\n    implementation 'org.ex:left:1.0'\n}\n",
            ),
        ],
        Row,
    ),
    // The included build is named by a file, or in a way that is not read.
    (
        "b/included-by-file",
        LEFT,
        &[
            ("settings.gradle", "includeBuild(file(\"conventions\"))\n"),
            ("build.gradle", "plugins { id 'org.ex.conventions' }\n"),
            (
                "conventions/build.gradle",
                "plugins { id 'java-gradle-plugin' }\n",
            ),
        ],
        BUILD,
    ),
    (
        "b/included-by-value",
        LEFT,
        &[
            (
                "settings.gradle",
                "['conventions'].each { includeBuild(it) }\n",
            ),
            ("build.gradle", "plugins { id 'org.ex.conventions' }\n"),
            (
                "conventions/build.gradle",
                "plugins { id 'java-gradle-plugin' }\n",
            ),
        ],
        BUILD,
    ),
    (
        "b/included-from-outside",
        LEFT,
        &[
            ("settings.gradle", "includeBuild '../conventions'\n"),
            ("build.gradle", "plugins { id 'org.ex.conventions' }\n"),
        ],
        BUILD,
    ),
    // One whose id is known and who adds nothing stays complete.
    (
        "b/included-by-file-healthy",
        LEFT,
        &[
            ("settings.gradle", "includeBuild(file(\"conventions\"))\n"),
            (
                "build.gradle",
                "plugins { id 'java' }\ndependencies {\n    implementation 'org.ex:left:1.0'\n}\n",
            ),
            (
                "conventions/build.gradle",
                "plugins { id 'java-gradle-plugin' }\n",
            ),
        ],
        Row,
    ),
    // The row without a usable name is written in the convention script; the
    // project that applies it lacks it.
    gradle!(
        "b/nameless-in-a-convention",
        BUILD,
        "plugins { id 'conv' }\n",
        (
            "buildSrc/src/main/groovy/conv.gradle",
            "def left = find()\ndependencies {\n    implementation left\n}\n"
        )
    ),
    // For another project than that of the script, which has the row.
    (
        "b/for-another-project",
        LEFT,
        &[
            ("settings.gradle", "include ':svc'\n"),
            (
                "build.gradle",
                "project(':svc') {\n    dependencies {\n        implementation 'org.ex:left:1.0'\n    }\n}\n",
            ),
            ("svc/build.gradle", JAVA),
        ],
        Row,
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
        "plugins { id 'java' }\ndependencies {\n    implementation 'org.ex:left:1.0'\n}\ntasks.register('list') { doLast { println configurations.runtimeClasspath.files } }\n",
        (
            "buildSrc/src/main/kotlin/Versions.kt",
            "object Versions { const val left = \"1.0\" }\n"
        )
    ),
    // A closure that is kept for later, and other forms of a declaration.
    gradle!(
        "b/kept-closure",
        BUILD,
        "plugins { id 'java' }\next.common = {\n    dependencies {\n        implementation 'org.ex:left:1.0'\n    }\n}\nproject.with(common)\n"
    ),
    gradle!(
        "b/configuration-index",
        Row,
        "plugins { id 'java' }\ndependencies {\n    configurations[\"implementation\"](\"org.ex:left:1.0\")\n}\n"
    ),
    gradle!(
        "b/configuration-named",
        BUILD,
        "plugins { id 'java' }\ndependencies {\n    configurations.named('implementation').get()('org.ex:left:1.0')\n}\n"
    ),
    (
        "b/kept-platform",
        LEFT,
        &[
            ("settings.gradle.kts", "rootProject.name = \"app\"\n"),
            (
                "build.gradle.kts",
                "plugins { java }\ndependencies {\n    val bom = platform(\"org.ex:left:1.0\")\n    implementation(bom)\n}\n",
            ),
        ],
        Row,
    ),
    gradle!(
        "b/protoc",
        Row,
        "plugins { id 'java' }\nprotobuf {\n    protoc {\n        artifact = 'org.ex:left:1.0'\n    }\n}\n"
    ),
    gradle!(
        "b/protoc-plugin",
        Row,
        "plugins { id 'java' }\nprotobuf {\n    plugins {\n        id('grpc') {\n            artifact = 'org.ex:left:1.0'\n        }\n    }\n}\n"
    ),
    // --- Gradle: every way to apply a plugin.
    gradle!(
        "c/alias-script",
        Row,
        "plugins { alias(libs.plugins.my.left) }\n",
        CATALOG,
        LEFT_SCRIPT
    ),
    gradle!(
        "c/alias-class",
        BUILD,
        "plugins { alias(libs.plugins.my.left) }\n",
        CATALOG,
        LEFT_CLASS
    ),
    gradle!(
        "c/alias-command",
        BUILD,
        "plugins { alias libs.plugins.my.left }\n",
        CATALOG,
        LEFT_CLASS
    ),
    gradle!(
        "c/alias-registered",
        BUILD,
        "plugins { alias(libs.plugins.my.left) }\n",
        (
            "gradle/libs.versions.toml",
            "[plugins]\nmy-left = { id = \"my.left\", version = \"1.0\" }\n"
        ),
        LEFT_CLASS,
        LEFT_ID
    ),
    gradle!(
        "c/alias-unspecified",
        BUILD,
        "plugins { alias(libs.plugins.my.left) }\n",
        (
            "gradle/libs.versions.toml",
            "[plugins]\nmy-left = { id = \"my.left\", version = \"unspecified\" }\n"
        ),
        LEFT_CLASS
    ),
    // Nothing says what plugin this is.
    gradle!(
        "c/alias-unknown",
        BUILD,
        "plugins { alias(libs.plugins.my.right) }\n",
        CATALOG
    ),
    gradle!(
        "c/alias-no-catalog",
        BUILD,
        "plugins { alias(libs.plugins.my.left) }\n"
    ),
    gradle!(
        "c/id-computed",
        BUILD,
        "plugins { id(\"my.${side}\") }\n",
        LEFT_SCRIPT
    ),
    gradle!(
        "c/id-of-alias",
        Row,
        "plugins { id(libs.plugins.my.left.get().pluginId) }\n",
        CATALOG,
        LEFT_SCRIPT
    ),
    gradle!("c/accessor", Row, "plugins { my.left }\n", LEFT_SCRIPT),
    gradle!(
        "c/kotlin",
        Row,
        "plugins { kotlin(\"left\") }\n",
        (
            "buildSrc/src/main/kotlin/org.jetbrains.kotlin.left.gradle.kts",
            "dependencies {\n    implementation(\"org.ex:left:1.0\")\n}\n"
        )
    ),
    gradle!(
        "c/package",
        Row,
        "plugins { id 'org.ex.left' }\n",
        (
            "buildSrc/src/main/kotlin/org/ex/left.gradle.kts",
            "package org.ex\n\nplugins { java }\ndependencies {\n    implementation(\"org.ex:left:1.0\")\n}\n"
        )
    ),
    gradle!(
        "c/apply-named",
        Row,
        "apply plugin: 'my.left'\n",
        LEFT_SCRIPT
    ),
    gradle!(
        "c/apply-alias",
        Row,
        "apply(plugin: libs.plugins.my.left.get().pluginId)\n",
        CATALOG,
        LEFT_SCRIPT
    ),
    gradle!(
        "c/apply-closure",
        Row,
        "apply { plugin 'my.left' }\n",
        LEFT_SCRIPT
    ),
    gradle!(
        "c/apply-variable",
        BUILD,
        "def side = 'my.left'\napply plugin: side\n",
        LEFT_SCRIPT
    ),
    gradle!(
        "c/plugins-apply",
        Row,
        "plugins.apply('my.left')\n",
        LEFT_SCRIPT
    ),
    gradle!(
        "c/manager",
        Row,
        "pluginManager.apply('my.left')\n",
        LEFT_SCRIPT
    ),
    gradle!(
        "c/manager-class",
        BUILD,
        "project.getPluginManager().apply(\"my.left\")\n",
        LEFT_CLASS
    ),
    gradle!(
        "c/manager-block",
        Row,
        "with(pluginManager) {\n    apply(\"my.left\")\n}\n",
        LEFT_SCRIPT
    ),
    gradle!(
        "c/manager-find",
        Row,
        "pluginManager.apply(libs.findPlugin(\"my-left\").get().get().pluginId)\n",
        CATALOG,
        LEFT_SCRIPT
    ),
    // A plugin that applies another.
    gradle!(
        "c/nested-script",
        Row,
        "plugins { alias(libs.plugins.my.outer) }\n",
        (
            "gradle/libs.versions.toml",
            "[plugins]\nmy-left = { id = \"my.left\" }\nmy-outer = { id = \"my.outer\" }\n"
        ),
        (
            "buildSrc/src/main/kotlin/my.outer.gradle.kts",
            "plugins { java }\npluginManager.apply(libs.plugins.my.left.get().pluginId)\n"
        ),
        LEFT_SCRIPT
    ),
    gradle!(
        "c/nested-class",
        BUILD,
        "plugins { alias(libs.plugins.my.left) }\n",
        CATALOG,
        LEFT_ID,
        (
            "buildSrc/src/main/kotlin/LeftPlugin.kt",
            "class LeftPlugin : Plugin<Project> {\n    override fun apply(target: Project) {\n        target.pluginManager.apply(\"my.inner\")\n    }\n}\n"
        ),
        (
            "buildSrc/src/main/kotlin/my.inner.gradle.kts",
            "dependencies {\n    implementation(\"org.ex:left:1.0\")\n}\n"
        )
    ),
    gradle!(
        "c/nested-helper",
        BUILD,
        "plugins { alias(libs.plugins.my.left) }\n",
        CATALOG,
        LEFT_ID,
        (
            "buildSrc/src/main/kotlin/LeftPlugin.kt",
            "class LeftPlugin : Plugin<Project> {\n    override fun apply(target: Project) {\n        target.common()\n    }\n}\n"
        ),
        (
            "buildSrc/src/main/kotlin/Common.kt",
            "fun Project.common() {\n    dependencies { add(\"implementation\", \"org.ex:left:1.0\") }\n}\n"
        )
    ),
    gradle!(
        "c/applied-script",
        BUILD,
        "apply from: 'gradle/more.gradle'\n",
        ("gradle/more.gradle", "apply plugin: 'my.left'\n"),
        LEFT_SCRIPT
    ),
    // To other projects, and in settings.
    (
        "c/subprojects",
        LEFT,
        &[
            (
                "settings.gradle",
                "rootProject.name = 'app'\ninclude 'svc'\n",
            ),
            (
                "build.gradle",
                "plugins { alias(libs.plugins.my.left) apply false }\nsubprojects {\n    apply plugin: 'my.left'\n}\n",
            ),
            ("svc/build.gradle", "\n"),
            CATALOG,
            LEFT_SCRIPT,
        ],
        Row,
    ),
    (
        "c/subprojects-class",
        LEFT,
        &[
            (
                "settings.gradle",
                "rootProject.name = 'app'\ninclude 'svc'\n",
            ),
            (
                "build.gradle",
                "allprojects {\n    pluginManager.apply(libs.plugins.my.left.get().pluginId)\n}\n",
            ),
            ("svc/build.gradle", "\n"),
            CATALOG,
            LEFT_CLASS,
        ],
        SVC,
    ),
    (
        "c/one-project",
        LEFT,
        &[
            (
                "settings.gradle",
                "rootProject.name = 'app'\ninclude 'svc'\n",
            ),
            (
                "build.gradle",
                "project(':svc') {\n    apply plugin: 'my.left'\n}\n",
            ),
            ("svc/build.gradle", "\n"),
            LEFT_SCRIPT,
        ],
        SVC,
    ),
    (
        "c/apply-false",
        LEFT,
        &[
            (
                "settings.gradle",
                "rootProject.name = 'app'\ninclude 'svc'\n",
            ),
            (
                "build.gradle",
                "plugins { alias(libs.plugins.my.left) apply false }\n",
            ),
            (
                "svc/build.gradle",
                "plugins { alias(libs.plugins.my.left) }\n",
            ),
            CATALOG,
            LEFT_CLASS,
        ],
        SVC,
    ),
    (
        "c/settings-plugin",
        LEFT,
        &[
            (
                "settings.gradle",
                "pluginManagement { includeBuild('build-logic') }\nplugins { id 'my.every' }\nrootProject.name = 'app'\n",
            ),
            ("build.gradle", JAVA),
            (
                "build-logic/src/main/kotlin/my.every.settings.gradle.kts",
                "gradle.beforeProject {\n    dependencies.add(\"implementation\", \"org.ex:left:1.0\")\n}\n",
            ),
        ],
        Not("settings.gradle"),
    ),
    (
        "c/settings-class",
        LEFT,
        &[
            (
                "settings.gradle",
                "pluginManagement { includeBuild('build-logic') }\nplugins { id 'my.left' }\nrootProject.name = 'app'\n",
            ),
            ("build.gradle", JAVA),
            (
                "build-logic/src/main/kotlin/LeftPlugin.kt",
                "class LeftPlugin : Plugin<Settings> {\n    override fun apply(s: Settings) {\n        s.gradle.beforeProject { dependencies.add(\"implementation\", \"org.ex:left:1.0\") }\n    }\n}\n",
            ),
        ],
        Not("settings.gradle"),
    ),
    (
        "c/settings-every-project",
        LEFT,
        &[
            (
                "settings.gradle",
                "rootProject.name = 'app'\ngradle.beforeProject {\n    apply plugin: 'my.left'\n}\n",
            ),
            ("build.gradle", JAVA),
            LEFT_SCRIPT,
        ],
        Not("settings.gradle"),
    ),
    // Plugins that add nothing, beside one that does and is not applied.
    gradle!(
        "c/healthy",
        Healthy,
        "plugins {\n    alias(libs.plugins.my.plain)\n    alias(libs.plugins.outside)\n    alias(libs.plugins.my.left) apply false\n}\n",
        (
            "gradle/libs.versions.toml",
            "[plugins]\nmy-left = { id = \"my.left\" }\nmy-plain = { id = \"my.plain\", version = \"unspecified\" }\noutside = { id = \"org.ex.outside\", version = \"1.0\" }\n"
        ),
        LEFT_CLASS,
        (
            "buildSrc/build.gradle.kts",
            "plugins { `kotlin-dsl` }\ngradlePlugin {\n    plugins {\n        register(\"left\") {\n            id = \"my.left\"\n            implementationClass = \"LeftPlugin\"\n        }\n        register(\"plain\") {\n            id = libs.plugins.my.plain.get().pluginId\n            implementationClass = \"PlainPlugin\"\n        }\n    }\n}\n"
        ),
        (
            "buildSrc/src/main/kotlin/PlainPlugin.kt",
            "class PlainPlugin : Plugin<Project> {\n    override fun apply(target: Project) {\n        with(target.pluginManager) { apply(\"java-library\") }\n    }\n}\n"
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
    csproj!(
        "d/conditional-import",
        Not("App.csproj"),
        r#"<Import Project="eng\left.proj" Condition="Exists('eng\left.proj')"/>"#,
        ("eng/left.proj", PROJITEMS)
    ),
    csproj!(
        "d/projitems",
        Row,
        r#"<Import Project="shared\left.projitems" Label="Shared"/>"#,
        ("shared/left.projitems", PROJITEMS)
    ),
    csproj!(
        "d/conditional-absent",
        Healthy,
        r#"<Import Project="local.props" Condition="Exists('local.props')"/>"#
    ),
    csproj!(
        "d/items",
        Not("App.csproj"),
        r#"<ItemGroup><Wanted Include="Left"/><PackageReference Include="@(Wanted)" Version="1.0.0"/></ItemGroup>"#
    ),
    csproj!(
        "d/download",
        Row,
        r#"<ItemGroup><PackageDownload Include="Left" Version="[1.0.0]"/></ItemGroup>"#
    ),
    (
        "d/sdk",
        NET,
        &[("App.csproj", r#"<Project Sdk="Left/1.0.0"></Project>"#)],
        Not("App.csproj"),
    ),
    csproj!(
        "d/sdk-element",
        Not("App.csproj"),
        r#"<Sdk Name="Left" Version="1.0.0"/>"#
    ),
    csproj!(
        "d/sdk-import",
        Not("App.csproj"),
        r#"<Import Project="Sdk.props" Sdk="Left/1.0.0"/>"#
    ),
    (
        "d/sdk-without-packages",
        "nuget:microsoft.build.notargets",
        &[(
            "App.csproj",
            r#"<Project Sdk="Microsoft.Build.NoTargets/3.7.134"><PropertyGroup><TargetFramework>net10.0</TargetFramework></PropertyGroup></Project>"#,
        )],
        Row,
    ),
    // Packages that the SDK adds by itself.
    sdk!(
        "p/plain",
        NET,
        Healthy,
        "Microsoft.NET.Sdk",
        "<TargetFramework>net10.0</TargetFramework>"
    ),
    sdk!(
        "p/plain-web",
        NET,
        Healthy,
        "Microsoft.NET.Sdk.Web",
        "<TargetFramework>net8.0</TargetFramework>"
    ),
    sdk!(
        "p/standard",
        "nuget:netstandard.library",
        OfSdk,
        "Microsoft.NET.Sdk",
        "<TargetFramework>netstandard2.0</TargetFramework>"
    ),
    sdk!(
        "p/core",
        "nuget:microsoft.netcore.app",
        OfSdk,
        "Microsoft.NET.Sdk",
        "<TargetFramework>netcoreapp2.1</TargetFramework>"
    ),
    sdk!(
        "p/framework",
        "nuget:microsoft.netframework.referenceassemblies",
        OfSdk,
        "Microsoft.NET.Sdk",
        "<TargetFramework>net472</TargetFramework>"
    ),
    sdk!(
        "p/trimmable",
        "nuget:microsoft.net.illink.tasks",
        OfSdk,
        "Microsoft.NET.Sdk",
        "<TargetFramework>net10.0</TargetFramework><IsTrimmable>true</IsTrimmable>"
    ),
    sdk!(
        "p/aot-compatible",
        "nuget:microsoft.net.illink.tasks",
        OfSdk,
        "Microsoft.NET.Sdk",
        "<TargetFramework>net10.0</TargetFramework><IsAotCompatible>true</IsAotCompatible>"
    ),
    sdk!(
        "p/aot",
        "nuget:microsoft.dotnet.ilcompiler",
        Not("App.csproj"),
        "Microsoft.NET.Sdk",
        "<TargetFramework>net10.0</TargetFramework><PublishAot>true</PublishAot>"
    ),
    sdk!(
        "p/ready-to-run",
        NET,
        Not("App.csproj"),
        "Microsoft.NET.Sdk",
        "<TargetFramework>net10.0</TargetFramework><PublishReadyToRun>true</PublishReadyToRun>"
    ),
    sdk!(
        "p/baseline",
        "nuget:me",
        Row,
        "Microsoft.NET.Sdk",
        "<TargetFramework>net10.0</TargetFramework><PackageId>Me</PackageId><EnablePackageValidation>true</EnablePackageValidation><PackageValidationBaselineVersion>1.0.0</PackageValidationBaselineVersion>"
    ),
    sdk!(
        "p/mstest",
        "nuget:mstest.testframework",
        Not("App.csproj"),
        "MSTest.Sdk/3.8.3",
        "<TargetFramework>net9.0</TargetFramework>"
    ),
    (
        "p/component",
        "nuget:microsoft.aspnetcore.app.internal.assets",
        &[
            (
                "App.csproj",
                r#"<Project Sdk="Microsoft.NET.Sdk.Web"><PropertyGroup><TargetFramework>net10.0</TargetFramework></PropertyGroup></Project>"#,
            ),
            ("Pages/Home.razor", "<p/>"),
        ],
        OfSdk,
    ),
    // A build for each of several frameworks does not see the one of the file.
    sdk!(
        "p/two-frameworks",
        NET,
        Not("App.csproj"),
        "Microsoft.NET.Sdk",
        "<TargetFrameworks>net8.0;net9.0</TargetFrameworks><TargetFramework/>",
        r#"<ItemGroup><PackageReference Include="Left$(TargetFramework)" Version="1.0.0"/></ItemGroup>"#
    ),
    sdk!(
        "p/two-frameworks-import",
        NET,
        Not("App.csproj"),
        "Microsoft.NET.Sdk",
        "<TargetFrameworks>net8.0;net9.0</TargetFrameworks><TargetFramework/><Copy>$(TargetFramework)</Copy>",
        r#"<Import Project="$(Copy).props" Condition="Exists('$(Copy).props')"/>"#
    ),
    csproj!(
        "p/empty-entry",
        Row,
        r#"<ItemGroup><PackageReference Include="$(More);Left" Version="1.0.0"/></ItemGroup>"#
    ),
    // The SDK adds the core library of F#.
    (
        "d/fsharp-update",
        "nuget:fsharp.core",
        &[(
            "App.fsproj",
            r#"<Project Sdk="Microsoft.NET.Sdk"><ItemGroup><PackageReference Update="FSharp.Core" Version="6.0.1"/></ItemGroup></Project>"#,
        )],
        Row,
    ),
    // A note on a file in a folder that an answer leaves out.
    (
        "d/hidden-name",
        NET,
        &[
            ("src/App.csproj", HIDDEN),
            ("src/Other.csproj", "<Project/>"),
            (".build/c.props", COMPUTED),
        ],
        Not("src/App.csproj"),
    ),
    (
        "d/hidden-target",
        NET,
        &[
            ("src/App.csproj", HIDDEN),
            (
                ".build/c.props",
                r#"<Project><Target Name="T"><ItemGroup><PackageReference Include="Left" Version="1.0.0"/></ItemGroup></Target></Project>"#,
            ),
        ],
        Not("src/App.csproj"),
    ),
    (
        "d/hidden-broken",
        NET,
        &[
            (
                "src/App.csproj",
                r#"<Project><Import Project="../.build/c.props" Condition="Exists('../.build/c.props')"/></Project>"#,
            ),
            (
                ".build/c.props",
                r#"<Project><ItemGroup><PackageReference Include="Left" Version="1.0.0"/></ItemGroup>"#,
            ),
        ],
        Not("src/App.csproj"),
    ),
    (
        "d/hidden-row",
        NET,
        &[("src/App.csproj", HIDDEN), (".build/c.props", PROJITEMS)],
        Row,
    ),
    // Names in another case.
    ("d/upper-project", NET, &[("App.CSPROJ", PROJITEMS)], Row),
    csproj!(
        "d/upper-import",
        Row,
        r#"<Import Project="a.Targets" Condition="Exists('a.Targets')"/>"#,
        ("a.Targets", PROJITEMS)
    ),
    csproj!(
        "d/upper-pattern",
        Row,
        r#"<Import Project="eng/*.props"/>"#,
        ("eng/A.PROPS", PROJITEMS)
    ),
    // Files that the toolset imports beside the project.
    csproj!("d/user", Row, "", ("App.csproj.user", PROJITEMS)),
    csproj!("d/obj", Row, "", ("obj/App.csproj.x.props", PROJITEMS)),
    csproj!(
        "d/remove-by-metadata",
        Row,
        r#"<ItemGroup><PackageReference Include="Left" Version="1.0.0"/><PackageReference Remove="@(PackageReference)" MatchOnMetadata="Nope"/></ItemGroup>"#
    ),
    (
        "d/own-sdk",
        NET,
        &[(
            "App.csproj",
            r#"<Project Sdk="Microsoft.NET.Sdk.Web"></Project>"#,
        )],
        Healthy,
    ),
    // --- Maven.
    pom!(
        "e/parent",
        LEFT,
        Parent("pom.xml"),
        "<parent><groupId>org.gone</groupId><artifactId>up</artifactId><version>1</version><relativePath/></parent>"
    ),
    pom!(
        "e/extension",
        LEFT,
        Row,
        "<build><extensions><extension><groupId>org.ex</groupId><artifactId>left</artifactId><version>1.0</version></extension></extensions></build>"
    ),
    pom!(
        "e/processor",
        LEFT,
        Row,
        "<build><plugins><plugin><artifactId>maven-compiler-plugin</artifactId><configuration><annotationProcessorPaths><path><groupId>org.ex</groupId><artifactId>left</artifactId><version>1.0</version></path></annotationProcessorPaths></configuration></plugin></plugins></build>"
    ),
    pom!(
        "e/processor-execution",
        LEFT,
        Row,
        "<profiles><profile><id>x</id><build><plugins><plugin><artifactId>maven-compiler-plugin</artifactId><executions><execution><configuration><annotationProcessorPaths><annotationProcessorPath><groupId>org.ex</groupId><artifactId>left</artifactId><version>1.0</version></annotationProcessorPath></annotationProcessorPaths></configuration></execution></executions></plugin></plugins></build></profile></profiles>"
    ),
    pom!(
        "e/module-gone",
        LEFT,
        Not("pom.xml"),
        "<packaging>pom</packaging><modules><module>a</module></modules>"
    ),
    pom!(
        "e/module-file",
        LEFT,
        Not("pom.xml"),
        "<packaging>pom</packaging><modules><module>a/pom-left.xml</module></modules>",
        ("a/pom-left.xml", "<project/>")
    ),
    // --- Python.
    (
        "g/dynamic-flake8",
        "pypi:left",
        &[
            (
                "pyproject.toml",
                "[build-system]\nrequires = [\"hatchling\"]\nbuild-backend = \"hatchling.build\"\n\n[project]\nname = \"app\"\ndynamic = [\"dependencies\"]\n",
            ),
            ("setup.cfg", "[flake8]\nmax-line-length = 100\n"),
        ],
        Not("pyproject.toml"),
    ),
    // Nothing says which tool builds it, and no file read here names a
    // requirement.
    (
        "g/dynamic-bare",
        "pypi:left",
        &[("pyproject.toml", DYNAMIC)],
        Not("pyproject.toml"),
    ),
    (
        "g/dynamic-bare-flake8",
        "pypi:left",
        &[
            ("pyproject.toml", DYNAMIC),
            ("setup.cfg", "[flake8]\nmax-line-length = 100\n"),
        ],
        Not("pyproject.toml"),
    ),
    (
        "g/dynamic-bare-setup-py",
        "pypi:left",
        &[
            ("pyproject.toml", DYNAMIC),
            ("setup.py", "from setuptools import setup\n\nsetup()\n"),
        ],
        Not("pyproject.toml"),
    ),
    (
        "g/dynamic-bare-setup-cfg",
        "pypi:left",
        &[
            ("pyproject.toml", DYNAMIC),
            ("setup.cfg", "[options]\ninstall_requires =\n    left>=1\n"),
        ],
        Row,
    ),
    // --- A Pipfile is not read.
    (
        "g/pipfile",
        "pypi:left",
        &[(
            "Pipfile",
            "[[source]]\nurl = \"https://pypi.org/simple\"\nname = \"pypi\"\n\n[packages]\nleft = \"*\"\n",
        )],
        Not("Pipfile"),
    ),
    (
        "g/pipfile-group",
        "pypi:left",
        &[
            ("svc/Pipfile", "[docs]\nleft = \"*\"\n"),
            ("svc/Pipfile.lock", "{}"),
        ],
        Not("svc/Pipfile"),
    ),
    (
        "g/pipfile-beside",
        "pypi:left",
        &[
            ("Pipfile", "[dev-packages]\nleft = \"*\"\n"),
            ("requirements.txt", "right==1.0\n"),
        ],
        Not("Pipfile"),
    ),
    // It names no package.
    (
        "g/pipfile-empty",
        "pypi:left",
        &[(
            "Pipfile",
            "[packages]\n\n[requires]\npython_version = \"3.12\"\n\n[scripts]\nrun = \"x\"\n",
        )],
        Healthy,
    ),
    // Poetry 2 reads what is dynamic from its own tables.
    (
        "g/dynamic-poetry",
        "pypi:left",
        &[(
            "pyproject.toml",
            "[build-system]\nrequires = [\"poetry-core>=2\"]\nbuild-backend = \"poetry.core.masonry.api\"\n\n[project]\nname = \"app\"\nversion = \"1\"\ndynamic = [\"dependencies\"]\n\n[tool.poetry.dependencies]\nleft = \"^1.0\"\n",
        )],
        Row,
    ),
    (
        "g/dynamic-setuptools",
        "pypi:left",
        &[
            (
                "pyproject.toml",
                "[build-system]\nrequires = [\"setuptools\"]\nbuild-backend = \"setuptools.build_meta\"\n\n[project]\nname = \"app\"\ndynamic = [\"dependencies\"]\n",
            ),
            ("setup.cfg", "[options]\ninstall_requires =\n    left>=1\n"),
        ],
        Healthy,
    ),
    (
        "g/flit",
        "pypi:left",
        &[(
            "pyproject.toml",
            "[build-system]\nrequires = [\"flit_core\"]\nbuild-backend = \"flit_core.buildapi\"\n\n[tool.flit.metadata]\nmodule = \"app\"\nauthor = \"x\"\nrequires = [\"left>=1\"]\n",
        )],
        Row,
    ),
    // `go get -tool` marks the module of a tool as indirect.
    (
        "g/go-tool",
        "go:example.com/left",
        &[(
            "go.mod",
            "module example.com/app\n\ngo 1.24\n\ntool example.com/left/cmd/gen\n\nrequire example.com/left v1.0.0 // indirect\n",
        )],
        Row,
    ),
    // An empty one keeps its folder out of the module around it.
    (
        "g/go-empty",
        "go:example.com/left",
        &[
            ("go.mod", "module example.com/app\n\ngo 1.21\n"),
            ("wasm/go.mod", ""),
        ],
        Healthy,
    ),
    // --- Members that are not in the tree.
    (
        "m/cargo",
        "cargo:left",
        &[("Cargo.toml", "[workspace]\nmembers = [\"a\"]\n")],
        Not("Cargo.toml"),
    ),
    (
        "m/cargo-glob",
        "cargo:left",
        &[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"crates/*\", \"./b\"]\n",
            ),
            ("crates/a/Cargo.toml", CARGO_A),
            (
                "b/Cargo.toml",
                "[package]\nname = \"b\"\nversion = \"0.1.0\"\n",
            ),
        ],
        Healthy,
    ),
    (
        "m/go-work",
        "go:example.com/left",
        &[("go.work", "go 1.21\n\nuse ./b\n")],
        Not("go.work"),
    ),
    (
        "m/uv",
        "pypi:left",
        &[(
            "pyproject.toml",
            "[project]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = []\n\n[tool.uv.workspace]\nmembers = [\"b\"]\n",
        )],
        Not("pyproject.toml"),
    ),
    (
        "m/npm-field",
        "npm:left",
        &[(
            "package.json",
            r#"{"name": "app", "private": true, "workspaces": ["packages/a"]}"#,
        )],
        Not("package.json"),
    ),
    (
        "m/npm-lock",
        "npm:left",
        &[
            (
                "package.json",
                r#"{"name": "app", "private": true, "workspaces": ["packages/*"], "dependencies": {"right": "1.0.0"}}"#,
            ),
            (
                "package-lock.json",
                r#"{"name": "app", "lockfileVersion": 3, "packages": {"": {"name": "app", "dependencies": {"right": "1.0.0"}}, "node_modules/right": {"version": "1.0.0"}, "packages/a": {"version": "1.0.0", "dependencies": {"left": "^1.0.0"}}, "node_modules/a": {"resolved": "packages/a", "link": true}}}"#,
            ),
        ],
        Not("package-lock.json"),
    ),
    (
        "m/pnpm-lock",
        "npm:left",
        &[
            (
                "package.json",
                r#"{"name": "app", "private": true, "dependencies": {"right": "1.0.0"}}"#,
            ),
            ("pnpm-workspace.yaml", "packages:\n  - 'packages/*'\n"),
            (
                "pnpm-lock.yaml",
                "lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    dependencies:\n      right:\n        specifier: 1.0.0\n        version: 1.0.0\n\n  packages/a:\n    dependencies:\n      left:\n        specifier: ^1.0.0\n        version: 1.0.0\n",
            ),
        ],
        Not("pnpm-lock.yaml"),
    ),
    (
        "m/npm-braces",
        "npm:left",
        &[
            (
                "package.json",
                r#"{"name": "app", "private": true, "workspaces": ["packages/{a,b}"]}"#,
            ),
            ("packages/b/package.json", r#"{"name": "b"}"#),
        ],
        Not("package.json"),
    ),
    (
        "m/npm-braces-healthy",
        "npm:left",
        &[
            (
                "package.json",
                r#"{"name": "app", "private": true, "workspaces": ["packages/{a,b}"]}"#,
            ),
            ("packages/a/package.json", r#"{"name": "a"}"#),
            ("packages/b/package.json", r#"{"name": "b"}"#),
        ],
        Healthy,
    ),
    (
        "m/rye",
        "pypi:left",
        &[(
            "pyproject.toml",
            "[project]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = []\n\n[tool.rye.workspace]\nmembers = [\"b\"]\n",
        )],
        Not("pyproject.toml"),
    ),
    // --- A package under another name, or in a place of its own.
    (
        "n/pnpm-catalog",
        "npm:left",
        &[
            ("package.json", ALIASED),
            ("pnpm-workspace.yaml", "catalog:\n  other: npm:left@1.0.0\n"),
        ],
        Row,
    ),
    (
        "n/yarn-catalog",
        "npm:left",
        &[
            ("package.json", ALIASED),
            (".yarnrc.yml", "catalog:\n  other: npm:left@1.0.0\n"),
        ],
        Row,
    ),
    (
        "n/bun-catalog",
        "npm:left",
        &[(
            "package.json",
            r#"{"name": "app", "workspaces": {"packages": [], "catalog": {"other": "npm:left@1.0.0"}}, "dependencies": {"other": "catalog:"}}"#,
        )],
        Row,
    ),
    (
        "n/no-catalog",
        "npm:left",
        &[("package.json", ALIASED)],
        Not("package.json"),
    ),
    (
        "n/catalog-override",
        "npm:left",
        &[
            ("package.json", r#"{"name": "app"}"#),
            (
                "pnpm-workspace.yaml",
                "catalog:\n  other: npm:left@1.0.0\noverrides:\n  other: 'catalog:'\n",
            ),
        ],
        Not("pnpm-workspace.yaml"),
    ),
    (
        "n/extension",
        "npm:left",
        &[
            ("package.json", r#"{"name": "app"}"#),
            (
                "pnpm-workspace.yaml",
                "packageExtensions:\n  other:\n    dependencies:\n      left: '1'\n",
            ),
        ],
        Healthy,
    ),
    (
        "n/extension-of-a-member",
        "npm:left",
        &[
            ("package.json", r#"{"name": "app"}"#),
            ("a/package.json", r#"{"name": "other"}"#),
            (
                "pnpm-workspace.yaml",
                "packages: ['a']\npackageExtensions:\n  other:\n    dependencies:\n      left: '1'\n",
            ),
        ],
        Not("a/package.json"),
    ),
    // --- A form that names no other package, or does and is told.
    (
        "n/range-after-npm",
        "npm:left",
        &[(
            "package.json",
            r#"{"name": "app", "dependencies": {"left": "npm:^1.0.0"}}"#,
        )],
        Row,
    ),
    (
        "n/catalog-anchor",
        "npm:left",
        &[
            ("package.json", ALIASED),
            (
                "pnpm-workspace.yaml",
                "catalog:\n  other: &v npm:left@1.0.0\n",
            ),
        ],
        Not("package.json"),
    ),
    (
        "n/catalog-twice",
        "npm:left",
        &[
            ("package.json", ALIASED),
            (
                ".yarnrc.yml",
                "catalog:\n  other: npm:left@1.0.0\ncatalogs:\n  default:\n    other: 1.0.0\n",
            ),
        ],
        Not("package.json"),
    ),
    (
        "n/override-of-the-root",
        "npm:left",
        &[(
            "package.json",
            r#"{"name": "app", "dependencies": {"other": "npm:left@1"}, "overrides": {"up": "$other"}}"#,
        )],
        Not("package.json"),
    ),
    (
        "n/override-with-a-range",
        "npm:left",
        &[(
            "package.json",
            r#"{"name": "app", "overrides": {"other": "npm:^1"}}"#,
        )],
        Healthy,
    ),
    (
        "n/yarn-extension-of-a-member",
        "npm:left",
        &[
            ("package.json", r#"{"name": "app"}"#),
            (
                ".yarnrc.yml",
                "packageExtensions:\n  app@*:\n    dependencies:\n      left: '1'\n",
            ),
        ],
        Not("package.json"),
    ),
    (
        "n/pbr-tests",
        "pypi:left",
        &[(
            "setup.cfg",
            "[metadata]\nname = app\n[backwards_compat]\ntests_require =\n    left\n",
        )],
        Row,
    ),
    (
        "n/pbr",
        "pypi:left",
        &[(
            "setup.cfg",
            "[metadata]\nname = app\nrequires_dist =\n    left\n",
        )],
        Row,
    ),
    csproj!(
        "n/assembly",
        Healthy,
        "<PropertyGroup><PackageId>$(AssemblyName)</PackageId></PropertyGroup>"
    ),
    // --- A folder that is a link.
    // `npm:2` is a package with that name.
    (
        "n/number-name",
        "npm:2",
        &[(
            "package.json",
            r#"{"name": "app", "packageManager": "npm@10.9.9", "dependencies": {"left": "npm:2"}}"#,
        )],
        Row,
    ),
    (
        "n/number-override",
        "npm:1.1.1",
        &[
            (
                "package.json",
                r#"{"name": "app", "packageManager": "pnpm@10.28.0"}"#,
            ),
            (
                "pnpm-workspace.yaml",
                "packages: [a]\noverrides:\n  left: npm:1.1.1\n",
            ),
            (
                "a/package.json",
                r#"{"name": "a", "dependencies": {"left": "npm:right@^1"}}"#,
            ),
        ],
        // It is one for the packages of others too.
        Not("pnpm-workspace.yaml"),
    ),
    (
        "n/pnpm-resolutions",
        "npm:left",
        &[(
            "package.json",
            r#"{"name": "app", "packageManager": "pnpm@12.30.1", "dependencies": {"other": "npm:left@1.0.0"}, "resolutions": {"other": "2.0.0"}}"#,
        )],
        Row,
    ),
    (
        "n/pnpm-old-resolutions",
        "npm:left",
        &[(
            "package.json",
            r#"{"name": "app", "packageManager": "pnpm@10.34.10", "dependencies": {"left": "npm:other@1.0.0"}, "resolutions": {"left": "2.0.0"}}"#,
        )],
        Row,
    ),
    (
        "n/rush-hooks",
        "npm:left",
        &[
            ("rush.json", RUSH),
            ("apps/a/package.json", r#"{"name": "a"}"#),
            ("common/config/rush/.pnpmfile.cjs", "module.exports = {}"),
        ],
        Not("apps/a/package.json"),
    ),
    (
        "n/rush-overrides",
        "npm:left",
        &[
            ("rush.json", RUSH),
            (
                "apps/a/package.json",
                r#"{"name": "a", "dependencies": {"other": "1.0.0"}}"#,
            ),
            (
                "common/config/rush/pnpm-config.json",
                "{ // all\n \"globalOverrides\": {\"other\": \"npm:left@1\"} }",
            ),
        ],
        Not("apps/a/package.json"),
    ),
    (
        "n/rush",
        "npm:left",
        &[
            ("rush.json", RUSH),
            (
                "apps/a/package.json",
                r#"{"name": "a", "dependencies": {"left": "1.0.0"}}"#,
            ),
            ("common/config/rush/pnpm-config.json", "{ /* none */ }"),
        ],
        Row,
    ),
    (
        "n/number-unknown",
        "npm:2",
        &[(
            "package.json",
            r#"{"name": "app", "dependencies": {"left": "npm:2"}}"#,
        )],
        Not("package.json"),
    ),
    (
        "k/npm",
        "npm:left",
        &[
            (
                "package.json",
                r#"{"name": "app", "private": true, "workspaces": ["packages/*"]}"#,
            ),
            ("packages/a", "link:../secret-target"),
        ],
        Not("package.json"),
    ),
    (
        "k/cargo",
        "cargo:left",
        &[
            ("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n"),
            ("crates/a", "link:../secret-target"),
        ],
        Not("Cargo.toml"),
    ),
    // The folder of the members is the link.
    (
        "k/npm-packages",
        "npm:left",
        &[
            (
                "package.json",
                r#"{"name": "app", "private": true, "workspaces": ["packages/*"]}"#,
            ),
            ("packages", "link:../secret-target"),
        ],
        Not("package.json"),
    ),
    (
        "k/cargo-crates",
        "cargo:left",
        &[
            ("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n"),
            ("crates", "link:../secret-target"),
        ],
        Not("Cargo.toml"),
    ),
    (
        "k/cargo-excluded",
        "cargo:left",
        &[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"crates/a\"]\n",
            ),
            ("crates/a", "link:../secret-target"),
        ],
        Healthy,
    ),
    (
        "k/gradle-above",
        LEFT,
        &[
            (
                "settings.gradle",
                "rootProject.name = 'app'\ninclude 'libs:a'\n",
            ),
            ("build.gradle", JAVA),
            ("libs", "link:../secret-target"),
        ],
        Not("settings.gradle"),
    ),
    // The same with submodules: at the folder of the member, above, below.
    (
        "k/uv-submodule",
        "pypi:left",
        &[
            (
                "pyproject.toml",
                "[project]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = []\n\n[tool.uv.workspace]\nmembers = [\"packages/*\"]\n",
            ),
            ("packages/a", SUBMODULE),
        ],
        Not("pyproject.toml"),
    ),
    (
        "k/uv-submodule-above",
        "pypi:left",
        &[
            (
                "pyproject.toml",
                "[project]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = []\n\n[tool.uv.workspace]\nmembers = [\"packages/*\"]\n",
            ),
            ("packages", SUBMODULE),
        ],
        Not("pyproject.toml"),
    ),
    (
        "k/uv-submodule-below",
        "pypi:left",
        &[
            (
                "pyproject.toml",
                "[project]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = []\n\n[tool.uv.workspace]\nmembers = [\"packages/**\"]\n",
            ),
            ("packages/a/b", SUBMODULE),
        ],
        Not("pyproject.toml"),
    ),
    (
        "k/uv-submodule-other",
        "pypi:left",
        &[
            (
                "pyproject.toml",
                "[project]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = []\n\n[tool.uv.workspace]\nmembers = [\"packages/*\"]\n",
            ),
            ("docs/a", SUBMODULE),
        ],
        Healthy,
    ),
    (
        "k/gradle-submodule",
        LEFT,
        &[
            (
                "settings.gradle",
                "rootProject.name = 'app'\ninclude 'libs:a'\n",
            ),
            ("build.gradle", JAVA),
            ("libs/a", SUBMODULE),
        ],
        Not("settings.gradle"),
    ),
    (
        "k/gradle-submodule-above",
        LEFT,
        &[
            (
                "settings.gradle",
                "rootProject.name = 'app'\ninclude 'libs:a'\n",
            ),
            ("build.gradle", JAVA),
            ("libs", SUBMODULE),
        ],
        Not("settings.gradle"),
    ),
    (
        "k/gradle-submodule-other",
        LEFT,
        &[
            (
                "settings.gradle",
                "rootProject.name = 'app'\ninclude 'libs:a'\n",
            ),
            ("build.gradle", JAVA),
            ("docs", SUBMODULE),
        ],
        Healthy,
    ),
    // `buildSrc` belongs to every build, and has the plugin of this id.
    (
        "k/gradle-buildsrc-submodule",
        LEFT,
        &[
            (
                "settings.gradle",
                "rootProject.name = 'app'\ninclude 'libs:a'\n",
            ),
            ("build.gradle", "plugins { id 'org.ex.own' }\n"),
            ("buildSrc", SUBMODULE),
        ],
        Not("build.gradle"),
    ),
    (
        "k/gradle-buildsrc-link",
        LEFT,
        &[
            (
                "settings.gradle",
                "rootProject.name = 'app'\ninclude 'libs:a'\n",
            ),
            ("build.gradle", "plugins { id 'org.ex.own' }\n"),
            ("buildSrc", "link:../secret-target"),
        ],
        Not("build.gradle"),
    ),
    (
        "k/gradle-buildsrc-unused",
        LEFT,
        &[
            (
                "settings.gradle",
                "rootProject.name = 'app'\ninclude 'libs:a'\n",
            ),
            ("build.gradle", JAVA),
            ("buildSrc", SUBMODULE),
        ],
        Healthy,
    ),
    // The folders of its sources, at every level, and those of an included
    // build of which another part is read.
    gradle!(
        "k/gradle-buildsrc-src",
        Not("build.gradle"),
        OWN,
        PLUGINS,
        ("buildSrc/src", SUBMODULE)
    ),
    gradle!(
        "k/gradle-buildsrc-src-link",
        Not("build.gradle"),
        OWN,
        PLUGINS,
        ("buildSrc/src", "link:../../secret-target")
    ),
    gradle!(
        "k/gradle-buildsrc-main",
        Not("build.gradle"),
        OWN,
        PLUGINS,
        ("buildSrc/src/main", SUBMODULE)
    ),
    gradle!(
        "k/gradle-buildsrc-groovy",
        Not("build.gradle"),
        OWN,
        PLUGINS,
        ("buildSrc/src/main/groovy", "link:../../../../secret-target")
    ),
    gradle!(
        "k/gradle-buildsrc-java",
        Not("build.gradle"),
        OWN,
        PLUGINS,
        ("buildSrc/src/main/java", SUBMODULE)
    ),
    gradle!(
        "k/gradle-buildsrc-kotlin",
        Not("build.gradle"),
        OWN,
        PLUGINS,
        ("buildSrc/src/main/kotlin", SUBMODULE)
    ),
    gradle!(
        "k/gradle-buildsrc-package",
        Not("build.gradle"),
        OWN,
        PLUGINS,
        ("buildSrc/src/main/java/org/ex", SUBMODULE)
    ),
    gradle!(
        "k/gradle-buildsrc-project",
        Not("build.gradle"),
        OWN,
        ("buildSrc/settings.gradle", "include 'conv'\n"),
        ("buildSrc/conv/build.gradle", PLUGINS.1),
        ("buildSrc/conv/src", SUBMODULE)
    ),
    (
        "k/gradle-included-src",
        LEFT,
        &[
            ("settings.gradle", "includeBuild 'build-logic'\n"),
            ("build.gradle", OWN),
            ("build-logic/settings.gradle", "include 'a', 'b'\n"),
            ("build-logic/a/build.gradle", PLUGINS.1),
            ("build-logic/a/src/main/java/A.java", "class A {}\n"),
            ("build-logic/b/build.gradle", PLUGINS.1),
            ("build-logic/b/src", SUBMODULE),
        ],
        Not("build.gradle"),
    ),
    // Whatever is away, wherever the logic is, and however it is used.
    (
        "k/gradle-included-nested",
        LEFT,
        &[
            ("settings.gradle", "includeBuild 'build-logic'\n"),
            (
                "build.gradle",
                "plugins { id 'org.ex.own' version '1.0' }\n",
            ),
            ("build-logic/settings.gradle", "includeBuild '../base'\n"),
            ("build-logic/build.gradle", PLUGINS.1),
            ("build-logic/src/main/java/A.java", "class A {}\n"),
            ("base/build.gradle", PLUGINS.1),
            ("base/src", SUBMODULE),
        ],
        Not("build.gradle"),
    ),
    gradle!(
        "k/gradle-buildsrc-helper",
        Not("build.gradle"),
        "org.ex.Helper.deps(project)\n",
        PLUGINS,
        (
            "buildSrc/src/main/java/org/ex",
            "link:../../../../../../secret-target"
        )
    ),
    gradle!(
        "k/gradle-buildsrc-src-unused",
        Healthy,
        JAVA,
        PLUGINS,
        ("buildSrc/src", SUBMODULE)
    ),
    gradle!(
        "k/gradle-buildsrc-test",
        Healthy,
        OWN,
        PLUGINS,
        ("buildSrc/src/test", SUBMODULE),
        ("buildSrc/docs", "link:../../secret-target")
    ),
    // Kotlin code there can have a function of any name.
    gradle!(
        "k/gradle-buildsrc-license",
        Healthy,
        "license()\n",
        PLUGINS,
        ("buildSrc/src", SUBMODULE)
    ),
    (
        "k/gradle-buildsrc-license-kts",
        LEFT,
        &[
            ("build.gradle.kts", "license()\n"),
            PLUGINS,
            ("buildSrc/src", SUBMODULE),
        ],
        Not("build.gradle.kts"),
    ),
    // Nothing is away, and the sources are in a folder that is not looked at.
    gradle_included!(
        "k/gradle-included-helper",
        Not("build.gradle"),
        "org.ex.Common.on(project)\n"
    ),
    gradle_included!("k/gradle-included-read", Healthy, ""),
    // `includeFlat`: a project beside the folder of the settings script.
    (
        "k/gradle-flat-submodule",
        LEFT,
        &[
            ("app/settings.gradle", "includeFlat 'x'\n"),
            ("app/build.gradle", JAVA),
            ("x", SUBMODULE),
        ],
        Not("app/settings.gradle"),
    ),
    (
        "k/gradle-flat-link",
        LEFT,
        &[
            ("app/settings.gradle", "includeFlat 'y', 'x'\n"),
            ("app/build.gradle", JAVA),
            ("x", "link:secret-target"),
        ],
        Not("app/settings.gradle"),
    ),
    (
        "k/gradle-flat-missing",
        LEFT,
        &[
            ("app/settings.gradle", "includeFlat 'x'\n"),
            ("app/build.gradle", JAVA),
            ("app/x", SUBMODULE),
        ],
        Healthy,
    ),
    // `project(':a')` is at another place, and that is the link.
    (
        "k/gradle-moved",
        LEFT,
        &[
            (
                "settings.gradle",
                "rootProject.name = 'app'\ninclude 'a'\nproject(':a').projectDir = file('libs/a')\n",
            ),
            ("build.gradle", JAVA),
            ("libs/a", "link:../secret-target"),
        ],
        Not("settings.gradle"),
    ),
    (
        "k/gradle-moved-away",
        LEFT,
        &[
            (
                "settings.gradle",
                "rootProject.name = 'app'\ninclude 'a'\nproject(':a').projectDir = file('libs/a')\n",
            ),
            ("build.gradle", JAVA),
            ("libs/a/build.gradle", JAVA),
            ("a", "link:../secret-target"),
        ],
        Healthy,
    ),
    (
        "k/uv",
        "pypi:left",
        &[
            (
                "pyproject.toml",
                "[project]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = []\n\n[tool.uv.workspace]\nmembers = [\"libs/*\"]\n",
            ),
            ("libs/a", "link:../secret-target"),
        ],
        Not("pyproject.toml"),
    ),
    (
        "k/gradle",
        LEFT,
        &[
            ("settings.gradle", "rootProject.name = 'app'\ninclude 'a'\n"),
            ("build.gradle", JAVA),
            ("a", "link:../secret-target"),
        ],
        Not("settings.gradle"),
    ),
    (
        "k/go",
        "go:example.com/left",
        &[
            ("go.work", "go 1.21\n\nuse ./b\n"),
            ("b", "link:../secret-target"),
        ],
        Not("go.work"),
    ),
    (
        "k/maven",
        LEFT,
        &[
            (
                "pom.xml",
                "<project><groupId>org.ex</groupId><artifactId>app</artifactId><version>1</version><packaging>pom</packaging><modules><module>a</module></modules></project>",
            ),
            ("a", "link:../secret-target"),
        ],
        Not("pom.xml"),
    ),
    (
        "k/healthy",
        "npm:left",
        &[
            (
                "package.json",
                r#"{"name": "app", "private": true, "workspaces": ["packages/*"]}"#,
            ),
            (
                "packages/a/package.json",
                r#"{"name": "a", "dependencies": {"left": "^1.0.0"}}"#,
            ),
            ("docs/latest", "link:v1"),
            ("packages/a/README.md", "link:../../README.md"),
        ],
        Healthy,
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
        if *body == SUBMODULE {
            let commit = "c".repeat(40);
            index.push_str(&format!("160000 {commit}\t{path}\0"));
            continue;
        }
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
/// The rows of an answer, with those that are only compared with.
fn rows(a: &Value) -> u64 {
    let out = &a["ok"]["results"];
    out["total"].as_u64().unwrap() + out["total_baselines"].as_u64().unwrap_or(0)
}

fn fixture() -> &'static Built {
    static F: OnceLock<Built> = OnceLock::new();
    F.get_or_init(|| {
        let dir = fixture_dir();
        let made = CASES
            .iter()
            .chain(FACTS)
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
                Not(_) | Parent(_) if alone => r.is_empty(),
                Not(file) => {
                    r.iter().any(|x| x == "computed_dependency")
                        && hint(&a, "computed_dependency")
                            .is_some_and(|h| h.contains(&format!("{repo}@main:{file}")))
                }
                Parent(file) => {
                    r == ["parent_not_read"]
                        && hint(&a, "parent_not_read")
                            .is_some_and(|h| h.contains(&format!("{repo}@main:{file}")))
                }
                OfSdk if tool == "lf_deps_resolved_versions" => r == ["unresolved_version"],
                Row | OfSdk if tool == "lf_deps_build_facts" => {
                    r.is_empty() || r == ["build_fact_missing"]
                }
                Row | OfSdk if tool == "lf_deps_dependents" => r.is_empty() && rows(&a) > 0,
                Row | OfSdk | Healthy => r.is_empty(),
            };
            if !ok {
                wrong.push(format!("{repo} {tool}: {r:?}, want {want:?}"));
            }
            assert!(!a.to_string().contains("secret-target"), "{a}");
        }
        // A call that asks for indirect packages does not hide it either,
        // and has one entry for all of it.
        if matches!(want, Not(_) | Parent(_)) {
            let args = json!({"coordinate": c, "include_transitive": true});
            let r = reasons(&ask(&core, "lf_deps_dependents", args));
            if r != ["indirect_not_read"] {
                wrong.push(format!("{repo}: {r:?} with include_transitive"));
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
fn a_plugin_is_read_or_disclosed_however_it_is_applied() {
    check("c/");
}

#[test]
fn msbuild_imports_and_items_are_read_or_disclosed() {
    check("d/");
}

#[test]
fn a_pom_is_read_with_its_extensions_and_processors() {
    check("e/");
}

#[test]
fn a_dynamic_pyproject_needs_a_file_that_declares() {
    check("g/");
}

#[test]
fn a_workspace_member_that_is_not_in_the_tree_is_disclosed() {
    check("m/");
}

#[test]
fn a_package_under_another_name_is_read_or_disclosed() {
    check("n/");
}

#[test]
fn a_package_that_the_dotnet_sdk_adds_is_read_or_disclosed() {
    check("p/");
}

#[test]
fn a_workspace_member_that_is_a_link_is_disclosed() {
    check("k/");
}

/// Declarations with a row and no build fact.
const FACTS: &[(&str, &str, Files, Want)] = &[
    gradle!(
        "f/subprojects",
        Row,
        "subprojects {\n    apply plugin: 'java'\n    dependencies {\n        implementation 'org.ex:left:1.0'\n    }\n}\n",
        ("svc/build.gradle", "\n")
    ),
    gradle!(
        "f/configure",
        Row,
        "configure(subprojects) {\n    apply plugin: 'java'\n    dependencies {\n        implementation 'org.ex:left:1.0'\n    }\n}\n",
        ("svc/build.gradle", "\n")
    ),
    gradle!(
        "f/convention",
        Row,
        "plugins { id 'org.ex.java' }\n",
        (
            "buildSrc/src/main/groovy/org.ex.java.gradle",
            "plugins { id 'java' }\ndependencies {\n    implementation 'org.ex:left:1.0'\n}\n"
        )
    ),
    gradle!(
        "f/add",
        Row,
        "plugins { id 'java' }\ndependencies {\n    add('implementation', 'org.ex:left:1.0')\n}\n"
    ),
    gradle!(
        "f/platform",
        Row,
        "plugins { id 'java' }\ndependencies {\n    implementation platform('org.ex:left:1.0')\n}\n"
    ),
    gradle!(
        "f/several",
        Row,
        "plugins { id 'java' }\ndependencies {\n    implementation 'org.ex:right:1.0', 'org.ex:left:1.0'\n}\n"
    ),
    (
        "f/kotlin-string",
        LEFT,
        &[
            ("settings.gradle.kts", "rootProject.name = \"app\"\n"),
            (
                "build.gradle.kts",
                "plugins { java }\ndependencies {\n    \"implementation\"(\"org.ex:left:1.0\")\n}\n",
            ),
        ],
        Row,
    ),
    pom!(
        "f/plugin-dependency",
        LEFT,
        Row,
        "<build><plugins><plugin><artifactId>maven-antrun-plugin</artifactId><version>3.1.0</version><dependencies><dependency><groupId>org.ex</groupId><artifactId>left</artifactId><version>1.0</version></dependency></dependencies></plugin></plugins></build>"
    ),
    pom!(
        "f/report-plugin",
        LEFT,
        Row,
        "<reporting><plugins><plugin><groupId>org.ex</groupId><artifactId>left</artifactId><version>1.0</version></plugin></plugins></reporting>"
    ),
];

/// What `lf_deps_dependents` lists and the build facts do not have is said,
/// for the coordinate and for the whole repository; where every declaration
/// has its fact, the answer is complete.
#[test]
fn build_facts_say_which_declarations_have_no_fact() {
    let f = fixture();
    let mut wrong = Vec::new();
    for (repo, c, ..) in FACTS {
        let core = core_on(f, &f.graph, &[repo], Arm::Deps);
        let a = ask(&core, "lf_deps_dependents", json!({"coordinate": c}));
        assert!(rows(&a) > 0, "{a}");
        for args in [
            json!({"repo": repo}),
            json!({"repo": repo, "coordinate": c}),
        ] {
            let a = ask(&core, "lf_deps_build_facts", args.clone());
            let found = a["ok"]["results"]["results"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["coordinate"] == json!(c));
            let said = hint(&a, "build_fact_missing").is_some();
            if found == said || a["ok"]["complete"] == json!(said) {
                wrong.push(format!("{args}: {:?}", reasons(&a)));
            }
        }
        // Another coordinate has no such gap.
        let other = json!({"repo": repo, "coordinate": "npm:left"});
        assert!(
            hint(
                &ask(&core, "lf_deps_build_facts", other),
                "build_fact_missing"
            )
            .is_none()
        );
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// A fact is one of the module that declares: another module's for the same
/// package does not stand for it. And a question about one module, by its
/// folder or its file, names the files of that module.
#[test]
fn a_missing_fact_is_said_for_its_own_module() {
    let dir = fixture_dir();
    let read = "plugins { id 'java' }\ndependencies {\n    implementation 'org.ex:left:1.0'\n}\n";
    let added =
        "plugins { id 'java' }\ndependencies {\n    add('implementation', 'org.ex:left:1.0')\n}\n";
    let settings = "rootProject.name = 'app'\ninclude 'a', 'b', 'c'\n";
    let b = build(
        &dir,
        vec![repo(
            &dir,
            "s/app",
            &[
                ("settings.gradle", settings),
                ("a/build.gradle", read),
                ("b/build.gradle", added),
                ("c/build.gradle", added),
            ],
        )],
    );
    let core = core_on(&b, &b.graph, &["s/app"], Arm::Deps);
    let named = |module: Option<&str>, c: Option<&str>| -> Vec<char> {
        let mut args = json!({"repo": "s/app"});
        if let Some(m) = module {
            args["module"] = json!(m);
        }
        if let Some(c) = c {
            args["coordinate"] = json!(c);
        }
        let h = hint(
            &ask(&core, "lf_deps_build_facts", args),
            "build_fact_missing",
        );
        let h = h.unwrap_or_default();
        ['a', 'b', 'c']
            .into_iter()
            .filter(|m| h.contains(&format!("s/app@main:{m}/build.gradle")))
            .collect()
    };
    for c in [None, Some(LEFT)] {
        assert_eq!(named(None, c), ['b', 'c']);
        assert_eq!(named(Some("a"), c), []);
        assert_eq!(named(Some("b"), c), ['b']);
        assert_eq!(named(Some("b/"), c), ['b']);
        assert_eq!(named(Some("b/build.gradle"), c), ['b']);
        assert_eq!(named(Some("a/build.gradle"), c), []);
    }
}

/// A plugin that is away and that one project applies can add to another one:
/// the build facts of that one are not complete either.
#[test]
fn a_plugin_that_is_away_leaves_no_module_complete() {
    let dir = fixture_dir();
    let make = |id: &str, a: &str| {
        let files = [
            ("settings.gradle", "include 'a', 'b'\n"),
            ("a/build.gradle", a),
            ("b/build.gradle", JAVA),
            PLUGINS,
            ("buildSrc/src", SUBMODULE),
        ];
        repo(&dir, id, &files)
    };
    let b = build(&dir, vec![make("t/own", OWN), make("t/java", JAVA)]);
    for (r, complete) in [("t/own", false), ("t/java", true)] {
        let core = core_on(&b, &b.graph, &[r], Arm::Deps);
        for module in ["a", "b"] {
            let args = json!({"repo": r, "module": module});
            let a = ask(&core, "lf_deps_build_facts", args);
            assert_eq!(a["ok"]["complete"], json!(complete), "{r} {module}: {a}");
        }
    }
}

/// A missing fact is one of the package that is asked for, declared by the
/// module, and of a test's module only when these are asked for.
#[test]
fn a_missing_fact_is_said_for_what_is_asked() {
    let dir = fixture_dir();
    let adds = |c: &str| {
        format!(
            "plugins {{ id 'java' }}\ndependencies {{\n    add('implementation', '{c}:1.0')\n}}\n"
        )
    };
    let (left, right) = (adds("org.ex:left"), adds("org.ex:right"));
    let settings = "rootProject.name = 'app'\ninclude 'a', 'b', 'tests:c'\n";
    let bom = "<project><groupId>org.ex</groupId><artifactId>b</artifactId><version>1</version><dependencyManagement><dependencies><dependency><groupId>org.ex</groupId><artifactId>bom</artifactId><version>1</version><type>pom</type><scope>import</scope></dependency></dependencies></dependencyManagement></project>";
    let b = build(
        &dir,
        vec![
            repo(
                &dir,
                "s/app",
                &[
                    ("settings.gradle", settings),
                    ("a/build.gradle", &left),
                    // What was locked is no declaration.
                    (
                        "a/gradle.lockfile",
                        "org.ex:left:1.0=compileClasspath\nempty=\n",
                    ),
                    ("b/build.gradle", &right),
                    ("tests/c/build.gradle", &left),
                ],
            ),
            repo_with(&dir, "s/bom", bom),
        ],
    );
    let core = core_on(&b, &b.graph, &["s/*"], Arm::Deps);
    let named = |repo: &str, c: Option<&str>, wide: bool| -> Vec<String> {
        let mut args = json!({"repo": repo, "include_nonprimary": wide});
        if let Some(c) = c {
            args["coordinate"] = json!(c);
        }
        let a = ask(&core, "lf_deps_build_facts", args);
        let h = hint(&a, "build_fact_missing").unwrap_or_default();
        let files = h.rsplit_once(": ").map_or("", |h| h.1).split(", ");
        files
            .map(str::to_string)
            .filter(|f| !f.is_empty())
            .collect()
    };
    let (a, b, c) = (
        "s/app@main:a/build.gradle",
        "s/app@main:b/build.gradle",
        "s/app@main:tests/c/build.gradle",
    );
    assert_eq!(named("s/app", None, false), [a, b]);
    assert_eq!(named("s/app", None, true), [a, b, c]);
    assert_eq!(named("s/app", Some(LEFT), false), [a]);
    assert_eq!(named("s/app", Some(LEFT), true), [a, c]);
    // An imported BOM is on no classpath, and is looked up by its name.
    assert!(named("s/bom", None, false).is_empty());
    let bom = Some("maven:org.ex:bom");
    assert_eq!(named("s/bom", bom, false), ["s/bom@main:pom.xml"]);
}

/// What the build of a parent runs with is the parent's: a module that
/// inherits from it does not list it as its own.
#[test]
fn a_build_extension_of_the_parent_is_not_listed_for_its_modules() {
    let dir = fixture_dir();
    let root = "<project><groupId>org.ex</groupId><artifactId>up</artifactId><version>1</version><packaging>pom</packaging><modules><module>a</module></modules><build><extensions><extension><groupId>org.ex</groupId><artifactId>left</artifactId><version>1.0</version></extension></extensions></build></project>";
    let child = "<project><parent><groupId>org.ex</groupId><artifactId>up</artifactId><version>1</version></parent><artifactId>a</artifactId></project>";
    let files = [("pom.xml", root), ("a/pom.xml", child)];
    let b = build(&dir, vec![repo(&dir, "t/pom", &files)]);
    let core = core_on(&b, &b.graph, &["t/pom"], Arm::Deps);
    let args = json!({"repo": "t/pom", "coordinate": LEFT, "include_nonprimary": true});
    let a = ask(&core, "lf_deps_build_facts", args);
    let rows = a["ok"]["results"]["results"].as_array().unwrap();
    let of: Vec<&str> = rows.iter().filter_map(|r| r["module"].as_str()).collect();
    assert_eq!(of, ["pom.xml"], "{a}");
}

/// A lockfile lists what the build used when it was written. Code that may
/// add a dependency makes the answer about indirect packages incomplete all
/// the same.
#[test]
fn a_lockfile_does_not_settle_what_code_adds() {
    let dir = fixture_dir();
    let locked = "plugins { id 'java' }\ndependencyLocking { lockAllConfigurations() }\ndependencies {\n    implementation 'org.ex:left:1.0'\n}\n";
    let adds = format!("{locked}project.dependencies.add('implementation', name)\n");
    let lock = "org.ex:left:1.0=compileClasspath,runtimeClasspath\nempty=\n";
    let make = |id: &str, script: &str| {
        let files = [
            SETTINGS,
            ("build.gradle", script),
            ("gradle.lockfile", lock),
        ];
        repo(&dir, id, &files)
    };
    let b = build(&dir, vec![make("t/adds", &adds), make("t/plain", locked)]);
    for (r, want) in [("t/plain", vec![]), ("t/adds", vec!["indirect_not_read"])] {
        let core = core_on(&b, &b.graph, &[r], Arm::Deps);
        let args = json!({"repo": r, "include_transitive": true});
        assert_eq!(
            reasons(&ask(&core, "lf_deps_dependencies", args)),
            want,
            "{r}"
        );
    }
}

/// Only a fact that the repository itself declares stands for a declaration:
/// one from another repository or ref may be from one that the caller cannot
/// see.
#[test]
fn a_fact_from_another_repository_does_not_stand_for_a_declaration() {
    let f = fixture();
    let dir = fixture_dir();
    let moved = |to: &str| {
        let graph = dir.join(to);
        std::fs::copy(&f.graph, &graph).unwrap();
        let conn = rusqlite::Connection::open(&graph).unwrap();
        let sql = format!("UPDATE bf_fact SET {to} = 'z/hidden' WHERE decl_repo = 'k/healthy'");
        assert!(conn.execute(&sql, []).unwrap() > 0);
        graph
    };
    let (repo, rf) = (moved("decl_repo"), moved("decl_ref"));
    for (graph, want) in [(&f.graph, false), (&repo, true), (&rf, true)] {
        let core = core_on(f, graph, &["k/healthy"], Arm::Deps);
        let a = ask(&core, "lf_deps_build_facts", json!({"repo": "k/healthy"}));
        assert_eq!(hint(&a, "build_fact_missing").is_some(), want, "{a}");
        assert!(
            !hint(&a, "build_fact_missing")
                .unwrap_or_default()
                .contains("hidden")
        );
    }
}

/// `publisher_not_read` is about packages that read `external`: one whose
/// publisher is known does not raise it.
#[test]
fn an_unread_publisher_matters_for_external_packages_only() {
    let dir = fixture_dir();
    let user = |dep: &str| format!(r#"{{"name": "user", "dependencies": {{"{dep}": "^1.0.0"}}}}"#);
    let (inside, outside) = (user("inside"), user("outside"));
    let b = build(
        &dir,
        vec![
            repo(&dir, "y/broken", &[("package.json", "{\n")]),
            repo(
                &dir,
                "y/pub",
                &[("package.json", r#"{"name": "inside", "version": "1.0.0"}"#)],
            ),
            repo(&dir, "y/uses-inside", &[("package.json", &inside)]),
            repo(&dir, "y/uses-outside", &[("package.json", &outside)]),
            repo(&dir, "x/broken", &[("pyproject.toml", "[project\n")]),
        ],
    );
    let uses = |rules: &[&str], r: &str| {
        let core = core_on(&b, &b.graph, rules, Arm::Deps);
        reasons(&ask(&core, "lf_deps_dependencies", json!({"repo": r})))
    };
    assert!(uses(&["y/*"], "y/uses-inside").is_empty());
    assert_eq!(uses(&["y/*"], "y/uses-outside"), ["publisher_not_read"]);
    let frozen = core_on(&b, &b.graph, &["y/*"], Arm::Deps1);
    let args = json!({"repo": "y/uses-outside"});
    let a = ask(&frozen, "lf_deps_dependencies", args);
    assert!(reasons(&a).is_empty(), "{a}");
    // Another ecosystem has none of its packages.
    assert!(uses(&["x/*", "y/uses-outside"], "y/uses-outside").is_empty());
    // A file that the answer names already is not named twice.
    let own = build(
        &fixture_dir(),
        vec![repo(
            &dir,
            "y/both",
            &[("package.json", &outside), ("more/package.json", "{\n")],
        )],
    );
    let core = core_on(&own, &own.graph, &["y/both"], Arm::Deps);
    let a = ask(&core, "lf_deps_dependencies", json!({"repo": "y/both"}));
    assert_eq!(reasons(&a), ["manifest_not_read"], "{a}");
}

/// A submodule names its repository itself: no manifest publishes it.
#[test]
fn a_submodule_has_no_publisher_to_look_for() {
    let dir = fixture_dir();
    let healthy = "[submodule \"x\"]\n\tpath = x\n\turl = https://h.invalid/o/x.git\n";
    let b = build(
        &dir,
        vec![
            repo(&dir, "y/sub", &[(".gitmodules", healthy), ("x", SUBMODULE)]),
            repo(&dir, "y/broken", &[(".gitmodules", "[submodule \"x\n")]),
        ],
    );
    let core = core_on(&b, &b.graph, &["y/*"], Arm::Deps);
    let a = ask(&core, "lf_deps_dependencies", json!({"repo": "y/sub"}));
    let row = &a["ok"]["results"]["results"][0];
    assert_eq!(row["resolution"]["kind"], json!("external"), "{a}");
    assert!(reasons(&a).is_empty(), "{a}");
    // Nor has it a build fact that could be missing.
    let a = ask(&core, "lf_deps_build_facts", json!({"repo": "y/sub"}));
    assert!(reasons(&a).is_empty(), "{a}");
    let a = ask(&core, "lf_deps_dependencies", json!({"repo": "y/broken"}));
    assert_eq!(reasons(&a), ["manifest_not_read"], "{a}");
}

/// Manifests of tests and examples count when the call asks for these, those
/// of the repository and those of the others that may depend on it.
#[test]
fn manifests_of_tests_count_when_they_are_asked_for() {
    let dir = fixture_dir();
    let lib = r#"{"name": "lib", "version": "1.0.0"}"#;
    let other = r#"{"name": "other", "version": "1.0.0"}"#;
    let b = build(
        &dir,
        vec![
            repo(&dir, "y/lib", &[("package.json", lib)]),
            repo(
                &dir,
                "y/tests",
                &[("package.json", other), ("tests/a/package.json", "{\n")],
            ),
            repo(
                &dir,
                "x/tests",
                &[
                    ("package.json", other),
                    ("tests/a/pyproject.toml", "[project\n"),
                ],
            ),
        ],
    );
    let said = |rules: &[&str], tool: &str, repo: &str, wide: bool| {
        let core = core_on(&b, &b.graph, rules, Arm::Deps);
        reasons(&ask(
            &core,
            tool,
            json!({"repo": repo, "include_nonprimary": wide}),
        ))
    };
    for (rules, tool, repo) in [
        (&["y/tests"][..], "lf_deps_dependencies", "y/tests"),
        // It publishes no Python package, so only its own files count here.
        (&["x/tests"], "lf_deps_publishes", "x/tests"),
        (&["y/*"], "lf_deps_publishes", "y/lib"),
    ] {
        assert!(said(rules, tool, repo, false).is_empty(), "{tool} {repo}");
        let wide = said(rules, tool, repo, true);
        assert_eq!(wide, ["manifest_not_read"], "{tool} {repo}");
    }
    assert!(said(&["y/*"], "lf_deps_dependencies", "y/lib", true).is_empty());
}

/// An imported file that is too large to be read, a link, or not text is noted
/// on the project, however it is imported; and a user file only on its own.
#[test]
fn an_imported_file_that_is_not_read_is_disclosed() {
    let dir = fixture_dir();
    let large = format!("{PROJITEMS}{}", " ".repeat(256 * 1024));
    let exists = r#"<Project><Import Project="../docs/c.props" Condition="Exists('../docs/c.props')"/></Project>"#;
    let pattern = r#"<Project><Import Project="../docs/*.props"/></Project>"#;
    let mut repos = Vec::new();
    let mut ids = Vec::new();
    for (by, project) in [("exists", exists), ("pattern", pattern)] {
        for (kind, text) in [
            ("large", large.as_str()),
            ("link", "link:../secret-target"),
            ("broken", "<Project>"),
        ] {
            let id = format!("w/{by}-{kind}");
            let files = [("src/App.csproj", project), ("docs/c.props", text)];
            repos.push(repo(&dir, &id, &files));
            ids.push(id);
        }
        let id = format!("w/{by}-read");
        let files = [("src/App.csproj", project), ("docs/c.props", PROJITEMS)];
        repos.push(repo(&dir, &id, &files));
    }
    let files = [
        ("src/App.csproj", "<Project/>"),
        ("src/App.csproj.user", COMPUTED),
        ("src/Other.csproj", "<Project/>"),
    ];
    repos.push(repo(&dir, "w/user", &files));
    let b = build(&dir, repos);
    let core = core_on(&b, &b.graph, &["w/*"], Arm::Deps);
    let said = |repo: &str, module: &str| {
        let args = json!({"repo": repo, "module": module});
        reasons(&ask(&core, "lf_deps_build_facts", args))
    };
    for id in ids {
        let a = ask(&core, "lf_deps_dependencies", json!({"repo": id}));
        assert_eq!(reasons(&a), ["computed_dependency"], "{id}");
        let hint = hint(&a, "computed_dependency").unwrap();
        assert!(
            hint.contains(&format!("{id}@main:src/App.csproj")),
            "{hint}"
        );
    }
    for id in ["w/exists-read", "w/pattern-read"] {
        let a = ask(&core, "lf_deps_dependencies", json!({"repo": id}));
        assert_eq!(reasons(&a), [""; 0], "{id}");
    }
    assert_eq!(said("w/user", "src/App.csproj"), ["computed_dependency"]);
    assert_eq!(said("w/user", "src/Other.csproj"), [""; 0]);
}

/// Every old project beside a `packages.config` has the rows of it.
#[test]
fn each_project_beside_a_packages_config_has_its_rows() {
    let dir = fixture_dir();
    let config = r#"<packages><package id="Left" version="1.0.0"/></packages>"#;
    let files = [
        ("A.csproj", "<Project/>"),
        ("B.csproj", "<Project/>"),
        ("packages.config", config),
    ];
    let b = build(&dir, vec![repo(&dir, "z/two", &files)]);
    let core = core_on(&b, &b.graph, &["z/two"], Arm::Deps);
    let a = ask(&core, "lf_deps_dependents", json!({"coordinate": NET}));
    assert_eq!(reasons(&a), [""; 0]);
    let text = a["ok"]["results"].to_string();
    for module in ["A.csproj", "B.csproj"] {
        assert!(text.contains(module), "{module} {text}");
    }
}

/// A project in a folder for documents is told of what a file there hides
/// when a call asks for that project.
#[test]
fn a_hidden_note_reaches_a_project_that_is_asked_for() {
    let dir = fixture_dir();
    let b = build(
        &dir,
        vec![repo(
            &dir,
            "z/docs",
            &[
                (
                    "docs/App.csproj",
                    "<Project><Import Project=\"../samples/c.props\"/></Project>",
                ),
                ("docs/Other.csproj", "<Project/>"),
                ("samples/c.props", COMPUTED),
            ],
        )],
    );
    let core = core_on(&b, &b.graph, &["z/docs"], Arm::Deps);
    let said = |module: &str| {
        let args = json!({"repo": "z/docs", "module": module});
        reasons(&ask(&core, "lf_deps_build_facts", args))
    };
    assert_eq!(said("docs/App.csproj"), ["computed_dependency"]);
    assert_eq!(said("docs/Other.csproj"), [""; 0]);
}

/// The core library of an F# project has a row, and only an answer about its
/// version says that this is not known.
#[test]
fn the_core_library_of_fsharp_is_a_dependency() {
    let dir = fixture_dir();
    let project = r#"<Project Sdk="Microsoft.NET.Sdk"/>"#;
    let b = build(&dir, vec![repo(&dir, "z/fs", &[("App.fsproj", project)])]);
    let core = core_on(&b, &b.graph, &["z/fs"], Arm::Deps);
    for (tool, args) in direct("z/fs", "nuget:fsharp.core") {
        let a = ask(&core, tool, args);
        let want: &[&str] = match tool {
            "lf_deps_resolved_versions" => &["unresolved_version"],
            _ => &[],
        };
        assert_eq!(reasons(&a), want, "{tool}");
        if tool == "lf_deps_dependents" {
            assert_eq!(rows(&a), 1);
        }
    }
}

/// What the .NET SDK adds says so in every answer, as text and as JSON, and a
/// package that is only downloaded to compare with is not one that is used.
#[test]
fn what_the_sdk_adds_says_so() {
    let dir = fixture_dir();
    let named = |id: &str, more: &str| {
        format!(
            r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net10.0</TargetFramework><PackageId>{id}</PackageId><Version>2.0.0</Version>{more}</PropertyGroup></Project>"#
        )
    };
    let baseline = "<EnablePackageValidation>true</EnablePackageValidation><PackageValidationBaselineVersion>1.0.0</PackageValidationBaselineVersion>";
    let old =
        format!("{baseline}<PackageValidationBaselineName>Old</PackageValidationBaselineName>");
    const OWN: &str = r#"<Project Sdk="Microsoft.NET.Sdk"><ItemGroup><PackageReference Include="Left" Version="1.0.0"/></ItemGroup></Project>"#;
    const LOCK: &str = r#"{"version": 1, "dependencies": {"net10.0": {"Left": {"type": "Direct", "requested": "[3.0.0, )", "resolved": "3.0.0"}}}}"#;
    let uses = |id: &str| {
        let item = format!(
            r#"<ItemGroup><PackageReference Include="{id}" Version="3.0.0"/></ItemGroup></Project>"#
        );
        named("New", &old).replace("</Project>", &item)
    };
    let core = |v: &str| {
        format!(
            r#"<Project Sdk="Microsoft.NET.Sdk"><ItemGroup><PackageReference Update="FSharp.Core" Version="{v}"/></ItemGroup></Project>"#
        )
    };
    let b = build(
        &dir,
        vec![
            repo(
                &dir,
                "z/core",
                &[("FSharp.Core.csproj", &named("FSharp.Core", ""))],
            ),
            repo(&dir, "z/old", &[("Old.csproj", &named("Old", ""))]),
            repo(&dir, "z/fs", &[("App.fsproj", &core("9.0.1"))]),
            repo(&dir, "z/base", &[("New.csproj", &named("New", &old))]),
            repo(&dir, "z/own", &[("Own.csproj", OWN)]),
            repo(
                &dir,
                "z/lock",
                &[("New.csproj", &uses("Left")), ("packages.lock.json", LOCK)],
            ),
            repo(&dir, "z/both", &[("New.csproj", &uses("Old"))]),
            repo(
                &dir,
                "z/gone",
                &[("New.csproj", &named("New", &old.replace("Old<", "Gone<")))],
            ),
        ],
    );
    let core = core_on(&b, &b.graph, &["z/*"], Arm::Deps);
    let said = |a: &Value, source: &str| {
        assert!(a["err"].is_null(), "{a}");
        let json = a["ok"]
            .to_string()
            .contains(&format!("\"source\":\"{source}\""));
        let text = a["text"]
            .as_str()
            .unwrap()
            .contains(&format!("via {source}"));
        assert_eq!(json, text, "{a}");
        json
    };
    for (r, c, source) in [
        ("z/fs", "nuget:fsharp.core", "sdk"),
        ("z/base", "nuget:old", "sdk-baseline"),
    ] {
        let all = [
            ("lf_deps_dependents", json!({"coordinate": c})),
            ("lf_deps_dependencies", json!({"repo": r})),
            ("lf_deps_build_facts", json!({"repo": r})),
            ("lf_deps_resolved_versions", json!({"coordinate": c})),
            (
                "lf_deps_impact",
                json!({"repo": if r == "z/fs" { "z/core" } else { "z/old" }}),
            ),
        ];
        for (tool, args) in all {
            let a = ask(&core, tool, args);
            assert!(said(&a, source), "{tool} {a}");
            // The project file, and no line.
            let file = if r == "z/fs" {
                "App.fsproj"
            } else {
                "New.csproj"
            };
            let cite = format!("{r}@main:{file}");
            let text = a["text"].as_str().unwrap();
            assert!(
                text.contains(&cite) && !text.contains(&format!("{cite}#L")),
                "{a}"
            );
        }
    }
    // It is older than what is published, and that says nothing.
    let a = ask(&core, "lf_deps_dependencies", json!({"repo": "z/base"}));
    assert_eq!(
        a["ok"]["results"]["results"][0]["compat"],
        json!("unknown"),
        "{a}"
    );
    // Which the edge says.
    let note = &a["ok"]["results"]["results"][0]["compat_note"];
    assert_eq!(
        note,
        &json!(lanternfish_deps::query::COMPAT_BASELINE),
        "{a}"
    );
    // It is listed among the versions, and no number counts it.
    for (args, rows) in [
        (json!({"coordinate": "nuget:old"}), Value::Null),
        (
            json!({"coordinate": "nuget:old", "range": "[1.0.0]", "outside": false}),
            json!({"inside": 0, "outside": 1, "maybe": 0, "unresolved": 0}),
        ),
    ] {
        let a = ask(&core, "lf_deps_resolved_versions", args);
        let out = &a["ok"]["results"];
        // Only `z/both` uses the package, in version 3.
        let listed = out["results"].as_array().unwrap();
        let old = listed
            .iter()
            .filter(|r| r["build"]["source"] == json!("sdk-baseline"));
        assert_eq!(json!(old.count()), out["total_baselines"], "{a}");
        assert_eq!(out["total_repos"], json!(1), "{a}");
        assert_eq!(out["total_baselines"], json!(3), "{a}");
        assert_eq!(out["rows"], rows, "{a}");
        let versions = out["versions"].as_array().unwrap();
        assert!(versions.iter().all(|v| v["value"] != json!("1.0.0")), "{a}");
        let text = a["text"].as_str().unwrap();
        assert!(text.contains("; 3 rows sdk-baseline, not counted"), "{a}");
    }
    // Nothing is built with it: no total counts it, and no step goes over it.
    let a = ask(
        &core,
        "lf_deps_dependents",
        json!({"coordinate": "nuget:old"}),
    );
    let out = &a["ok"]["results"];
    let numbers = ["total", "total_repos", "total_baselines"].map(|k| out[k].clone());
    assert_eq!(numbers, [json!(1), json!(1), json!(2)], "{a}");
    let repos: Vec<&Value> = out["results"].as_array().unwrap().iter().collect();
    let repos: Vec<&str> = repos.iter().map(|e| e["repo"].as_str().unwrap()).collect();
    assert_eq!(repos, ["z/both", "z/base", "z/lock"], "{a}");
    assert_eq!(out["publisher"]["dependent_repos"], json!(1), "{a}");
    let text = a["text"].as_str().unwrap();
    assert!(text.contains("; 2 edges sdk-baseline, not counted"), "{a}");
    let a = ask(&core, "lf_deps_impact", json!({"repo": "z/old"}));
    let out = &a["ok"]["results"];
    assert_eq!([&out["total"], &out["total_baselines"]], [1, 2], "{a}");
    assert_eq!(out["results"][0]["repo"], json!("z/both"), "{a}");
    let text = a["text"].as_str().unwrap();
    assert!(text.contains("; 2 repos sdk-baseline, not counted"), "{a}");
    assert!(text.contains("only compared: z/base nuget:old via"), "{a}");
    // One that packages are only compared with is no use, and is known.
    let a = ask(
        &core,
        "lf_deps_resolve",
        json!({"coordinate": "nuget:gone"}),
    );
    let out = &a["ok"]["results"];
    assert_eq!(out["dependent_repos"], json!(0), "{a}");
    assert_eq!(out["status"], json!("external"), "{a}");
    let a = ask(&core, "lf_deps_dependencies", json!({"repo": "z/both"}));
    let edge = &a["ok"]["results"]["results"][0];
    assert_eq!(edge["declared"].as_array().map(Vec::len), Some(2), "{a}");
    let note = edge["compat_note"].as_str().unwrap_or_default();
    assert!(note.contains("3.0.0"), "{a}");
    // What a file writes does not.
    let a = ask(&core, "lf_deps_dependencies", json!({"repo": "z/own"}));
    assert!(!said(&a, "sdk") && !said(&a, "sdk-baseline"), "{a}");

    let claim = |kind: &str, repo: &str, subject: Value| {
        let claims = json!({"claims": [{"kind": kind, "repo": repo, "subject": subject}]});
        let a = ask(&core, "verify_claims", claims);
        let r = &a["ok"]["results"][0];
        (
            r["verdict"].as_str().unwrap_or_default().to_string(),
            r.clone(),
            a.clone(),
        )
    };
    let (verdict, r, a) = claim(
        "depends_on",
        "z/fs",
        json!({"coordinate": "nuget:fsharp.core", "via": "direct"}),
    );
    assert_eq!(verdict, "supported", "{a}");
    assert_eq!(r["qualifiers"]["source"], json!("sdk"), "{a}");
    assert!(a["text"].as_str().unwrap().contains(".NET SDK adds"), "{a}");
    let in_range = |repo: &str, c: &str| {
        let subject = json!({"coordinate": c, "range": "[0.1,10)", "include_lock_only": false});
        claim("resolved_version_in_range", repo, subject)
    };
    let (_, r, a) = in_range("z/fs", "nuget:fsharp.core");
    assert_eq!(r["qualifiers"]["values"][0]["source"], json!("sdk"), "{a}");
    // The earlier release is not what the project is built with.
    for via in ["direct", "any"] {
        let subject = json!({"coordinate": "nuget:old", "via": via, "scope": "all"});
        let (verdict, _, a) = claim("depends_on", "z/base", subject);
        assert_ne!(verdict, "supported", "{a}");
    }
    let (verdict, r, a) = in_range("z/base", "nuget:old");
    assert_eq!(
        (verdict.as_str(), &r["reason_code"]),
        ("unverifiable", &json!("no_fact")),
        "{a}"
    );
    // Nor is a lockfile without it one that lacks something.
    let a = ask(&core, "lf_deps_build_facts", json!({"repo": "z/lock"}));
    assert!(!a.to_string().contains("lock_missing"), "{a}");
    let args = json!({"repo": "z/lock", "include_transitive": true});
    let a = ask(&core, "lf_deps_dependencies", args);
    assert!(reasons(&a).is_empty(), "{a}");
    // Beside a reference that counts it makes no version of its own.
    let claims = |range: &str| {
        let subject =
            json!({"coordinate": "nuget:old", "range": range, "include_lock_only": false});
        claim("resolved_version_in_range", "z/both", subject)
    };
    let (verdict, r, a) = claims("[3.0.0,)");
    assert_eq!(
        r["qualifiers"]["values"].as_array().map(Vec::len),
        Some(1),
        "{a}"
    );
    assert_ne!(verdict, "contradicted", "{a}");
}

/// What a repository publishes does not rest on the names of others, nor on
/// what a module that publishes nothing inherits.
#[test]
fn what_is_published_rests_on_its_own_files() {
    let dir = fixture_dir();
    let named = "[project]\nname = \"named\"\nversion = \"1\"\n";
    let setup = "from setuptools import setup\nsetup(name=NAME)\n";
    let orphan = "<project><parent><groupId>org.up</groupId><artifactId>up</artifactId><version>1</version><relativePath/></parent><artifactId>app</artifactId><properties><maven.deploy.skip>true</maven.deploy.skip></properties></project>";
    let b = build(
        &dir,
        vec![
            repo(&dir, "x/named", &[("pyproject.toml", named)]),
            repo(&dir, "x/computed", &[("setup.py", setup)]),
            repo(
                &dir,
                "x/orphan",
                &[("pyproject.toml", named), ("pom.xml", orphan)],
            ),
        ],
    );
    let core = core_on(&b, &b.graph, &["x/*"], Arm::Deps);
    for r in ["x/named", "x/orphan"] {
        let a = ask(&core, "lf_deps_publishes", json!({"repo": r}));
        assert_eq!(a["ok"]["results"]["total"], json!(1), "{a}");
        assert!(reasons(&a).is_empty(), "{a}");
    }
}

/// A path is repository content: a control character in it is written out.
#[test]
fn a_path_keeps_to_its_line() {
    let dir = fixture_dir();
    let script = "apply from: more\n";
    let b = build(
        &dir,
        vec![repo(
            &dir,
            "y/odd",
            &[("a\u{1b}[2J\nb/build.gradle", script)],
        )],
    );
    let core = core_on(&b, &b.graph, &["y/odd"], Arm::Deps);
    let a = ask(&core, "lf_deps_dependencies", json!({"repo": "y/odd"}));
    let h = hint(&a, "computed_dependency").unwrap();
    assert!(
        h.ends_with(r": y/odd@main:a\u{1b}[2J\nb/build.gradle"),
        "{h}"
    );
    assert!(!h.contains(char::is_control), "{h}");
}

/// A chain of parents is followed up to a length; a longer one counts as one
/// that hands something down.
#[test]
fn a_long_chain_of_parents_is_disclosed() {
    let dir = fixture_dir();
    let up = |n: usize| -> Vec<(String, String)> {
        (0..n)
            .map(|i| {
                let parent = match i + 1 == n {
                    true => "<groupId>org.up</groupId><version>1</version>".to_string(),
                    false => format!(
                        "<parent><groupId>org.up</groupId><artifactId>m{}</artifactId><version>1</version><relativePath>../m{}</relativePath></parent>",
                        i + 1, i + 1
                    ),
                };
                (
                    format!("m{i}/pom.xml"),
                    format!("<project>{parent}<artifactId>m{i}</artifactId><packaging>pom</packaging></project>"),
                )
            })
            .collect()
    };
    let child = "<project><parent><groupId>org.up</groupId><artifactId>m0</artifactId><version>1</version><relativePath/></parent><artifactId>app</artifactId></project>";
    for (n, want) in [(10, &[][..]), (70, &["inherited_not_listed"])] {
        let files = up(n);
        let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (&**p, &**t)).collect();
        let id = format!("z/up{n}");
        let sub = dir.join(n.to_string());
        std::fs::create_dir_all(&sub).unwrap();
        let b = build(
            &sub,
            vec![repo_with(&sub, "w/app", child), repo(&sub, &id, &files)],
        );
        let core = core_on(&b, &b.graph, &["*/*"], Arm::Deps);
        let a = ask(&core, "lf_deps_dependencies", json!({"repo": "w/app"}));
        assert_eq!(reasons(&a), want, "{n}: {a}");
    }
}

/// A name only the build knows hides who publishes a package.
#[test]
fn a_computed_project_name_is_disclosed_where_a_publisher_is_asked_for() {
    let dir = fixture_dir();
    let setup =
        "from setuptools import setup\nNAME = 'left'\nsetup(name=NAME, install_requires=[])\n";
    let user = "[project]\nname = \"user\"\nversion = \"1\"\ndependencies = [\"left>=1\"]\n";
    let b = build(
        &dir,
        vec![
            repo(&dir, "x/named", &[("setup.py", setup)]),
            repo(&dir, "x/user", &[("pyproject.toml", user)]),
            repo(&dir, "y/broken", &[("package.json", "{\n")]),
            repo(
                &dir,
                "y/user",
                &[(
                    "package.json",
                    r#"{"name": "user", "dependencies": {"left": "^1.0.0"}}"#,
                )],
            ),
            repo(&dir, "y/alone", &[("package.json", r#"{"name": "alone"}"#)]),
        ],
    );
    let all = core_on(&b, &b.graph, &["x/*", "y/*"], Arm::Deps);
    let publishes = |r: &str| ask(&all, "lf_deps_publishes", json!({"repo": r}));
    assert_eq!(reasons(&publishes("x/named")), ["computed_name"]);
    let resolve = |core: &Core, c: &str| ask(core, "lf_deps_resolve", json!({"coordinate": c}));
    assert_eq!(reasons(&resolve(&all, "pypi:left")), ["computed_name"]);
    // An edge that reads `external` may lead to such a project, or to one
    // whose manifest is broken.
    let uses = |core: &Core, r: &str| ask(core, "lf_deps_dependencies", json!({"repo": r}));
    for (r, file) in [
        ("x/user", "x/named@main:setup.py"),
        ("y/user", "y/broken@main:package.json"),
    ] {
        let a = uses(&all, r);
        assert_eq!(reasons(&a), ["publisher_not_read"], "{a}");
        assert!(
            hint(&a, "publisher_not_read").unwrap().ends_with(file),
            "{a}"
        );
        // Hidden is absent.
        let one = core_on(&b, &b.graph, &[r], Arm::Deps);
        assert!(reasons(&uses(&one, r)).is_empty());
    }
    let one = core_on(&b, &b.graph, &["x/user"], Arm::Deps);
    assert!(reasons(&resolve(&one, "pypi:left")).is_empty());
    // No edge to look up, nothing to say.
    assert!(reasons(&uses(&all, "y/alone")).is_empty());
}

/// Projects whose published name is computed, in every ecosystem that can
/// have one: the file, a package that the project may publish, and one that
/// it does not.
const COMPUTED_NAMES: &[(&str, &str, Files, &str, &str)] = &[
    (
        "q/net-id",
        "App.csproj",
        &[(
            "App.csproj",
            "<Project><PropertyGroup><PackageId>Org.$(X).Lib</PackageId></PropertyGroup></Project>",
        )],
        "nuget:org.left.lib",
        "nuget:org.left",
    ),
    (
        "q/net-assembly",
        "App.csproj",
        &[(
            "App.csproj",
            "<Project><PropertyGroup><AssemblyName>$(X)</AssemblyName></PropertyGroup></Project>",
        )],
        "nuget:left",
        "maven:org.ex:left",
    ),
    (
        "q/net-same-as-assembly",
        "App.csproj",
        &[(
            "App.csproj",
            "<Project><PropertyGroup><PackageId>$(AssemblyName)</PackageId><AssemblyName>Org.$(X).Lib</AssemblyName></PropertyGroup></Project>",
        )],
        "nuget:org.left.lib",
        "nuget:left",
    ),
    (
        "q/net-condition",
        "App.csproj",
        &[(
            "App.csproj",
            "<Project><PropertyGroup><PackageId>A</PackageId><PackageId Condition=\"'$(Y)' == '1'\">Left</PackageId></PropertyGroup></Project>",
        )],
        "nuget:left",
        "npm:left",
    ),
    (
        "q/net-tests",
        "App.Tests.csproj",
        &[(
            "App.Tests.csproj",
            "<Project><PropertyGroup><PackageId>Org.$(X)</PackageId></PropertyGroup></Project>",
        )],
        "nuget:org.left",
        "nuget:left",
    ),
    (
        "q/pom-artifact",
        "pom.xml",
        &[(
            "pom.xml",
            "<project><groupId>org.ex</groupId><artifactId>lib-${x}</artifactId><version>1</version></project>",
        )],
        "maven:org.ex:lib-left",
        "maven:org.ex:left",
    ),
    (
        "q/pom-group",
        "pom.xml",
        &[(
            "pom.xml",
            "<project><groupId>${x}</groupId><artifactId>left</artifactId><version>1</version></project>",
        )],
        "maven:org.ex:left",
        "maven:org.ex:right",
    ),
    (
        "q/gradle-group",
        "build.gradle",
        &[
            ("settings.gradle", "rootProject.name = 'left'\n"),
            ("build.gradle", "plugins { id 'java' }\ngroup = named()\n"),
        ],
        "maven:org.ex:left",
        "maven:org.ex:right",
    ),
    (
        "q/gradle-fallback",
        "svc/build.gradle",
        &[
            (
                "settings.gradle",
                "rootProject.name = 'app'\ninclude 'svc'\n",
            ),
            ("build.gradle", "group = 'org.ex'\n"),
            (
                "svc/build.gradle",
                "plugins { id 'java' }\ngroup = named()\n",
            ),
        ],
        "maven:org.other:svc",
        "maven:org.other:app",
    ),
    (
        "q/gradle-artifact",
        "build.gradle",
        &[
            SETTINGS,
            (
                "build.gradle",
                "plugins { id 'java' }\ngroup = 'org.ex'\narchivesBaseName = named()\n",
            ),
        ],
        "maven:org.ex:left",
        "maven:org.other:left",
    ),
    (
        "q/gradle-other-name",
        "build.gradle",
        &[
            SETTINGS,
            (
                "build.gradle",
                "plugins { id 'java' }\ngroup = named()\narchivesBaseName = 'left'\n",
            ),
        ],
        "maven:org.ex:left",
        "maven:org.ex:app",
    ),
    (
        "q/python",
        "setup.py",
        &[(
            "setup.py",
            "from setuptools import setup\nsetup(name=NAME)\n",
        )],
        "pypi:left",
        "npm:left",
    ),
];

/// Who asks for a package that a project with a computed name may publish is
/// told of that project; who asks for one that it does not publish is not.
#[test]
fn a_computed_name_matters_where_it_may_be_the_one_asked_for() {
    let dir = fixture_dir();
    let made = COMPUTED_NAMES.iter();
    let made = made.map(|(id, _, files, ..)| repo(&dir, id, files));
    let b = build(&dir, made.collect());
    let mut wrong = Vec::new();
    for (id, file, _, may, not) in COMPUTED_NAMES {
        let core = core_on(&b, &b.graph, &[id], Arm::Deps);
        let resolve = |c: &str| ask(&core, "lf_deps_resolve", json!({"coordinate": c}));
        let publishes = ask(&core, "lf_deps_publishes", json!({"repo": id}));
        for a in [resolve(may), publishes] {
            let named = hint(&a, "computed_name")
                .is_some_and(|h| h.ends_with(&format!(": {id}@main:{file}")));
            if reasons(&a) != ["computed_name"] || !named {
                wrong.push(format!("{id} {may}: {:?}", reasons(&a)));
            }
        }
        let r = reasons(&resolve(not));
        if !r.is_empty() {
            wrong.push(format!("{id} {not}: {r:?}"));
        }
        // The name says nothing of what the project uses.
        if id.starts_with("q/net") {
            let args = json!({"repo": id, "include_transitive": true});
            let r = reasons(&ask(&core, "lf_deps_dependencies", args));
            if !r.is_empty() {
                wrong.push(format!("{id} uses: {r:?}"));
            }
        }
        let frozen = core_on(&b, &b.graph, &[id], Arm::Deps1);
        let a = ask(&frozen, "lf_deps_resolve", json!({"coordinate": may}));
        assert!(!a.to_string().contains("computed_name"), "{a}");
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// A project that gives no group is listed as one that publishes nothing.
/// It still may be the one that is asked for by its name.
#[test]
fn a_project_without_a_group_may_be_the_one_asked_for() {
    let dir = fixture_dir();
    let files = [
        ("settings.gradle", "rootProject.name = 'left'\n"),
        ("build.gradle", JAVA),
    ];
    let b = build(&dir, vec![repo(&dir, "q/groupless", &files)]);
    let core = core_on(&b, &b.graph, &["q/groupless"], Arm::Deps);
    let resolve = |c: &str| reasons(&ask(&core, "lf_deps_resolve", json!({"coordinate": c})));
    assert_eq!(resolve(LEFT), ["computed_name"]);
    assert!(resolve("maven:org.ex:right").is_empty());
    let a = ask(&core, "lf_deps_publishes", json!({"repo": "q/groupless"}));
    assert!(reasons(&a).is_empty(), "{a}");
    let listed = a["ok"]["results"]["non_publishing"].to_string();
    assert!(listed.contains("no static group"), "{a}");
}

/// A package that reads `external` may come from a project with a computed
/// name, when that can be its name. A caller who cannot see the project gets
/// the same bytes as over a graph without it.
#[test]
fn a_hidden_computed_name_changes_no_byte() {
    let dir = fixture_dir();
    let user = "<Project><ItemGroup><PackageReference Include=\"Org.Left.Lib\" Version=\"1.0.0\" /></ItemGroup></Project>";
    let other = "<Project><ItemGroup><PackageReference Include=\"Other\" Version=\"1.0.0\" /></ItemGroup></Project>";
    let pom = "<project><groupId>org.u</groupId><artifactId>u</artifactId><version>1</version><dependencies><dependency><groupId>org.ex</groupId><artifactId>left</artifactId><version>1</version></dependency><dependency><groupId>org.ex</groupId><artifactId>lib-left</artifactId><version>1</version></dependency></dependencies></project>";
    let users = |dir: &Path| {
        vec![
            repo(dir, "u/net", &[("U.csproj", user)]),
            repo(dir, "u/other", &[("U.csproj", other)]),
            repo_with(dir, "u/pom", pom),
        ]
    };
    let hidden = COMPUTED_NAMES
        .iter()
        .map(|(id, _, files, ..)| repo(&dir, id, files));
    let with = build(&dir, users(&dir).into_iter().chain(hidden).collect());
    let bare = fixture_dir();
    let without = build(&bare, users(&bare));
    let uses = |rules: &[&str], r: &str| {
        let core = core_on(&with, &with.graph, rules, Arm::Deps);
        ask(&core, "lf_deps_dependencies", json!({"repo": r}))
    };
    let a = uses(&["u/*", "q/net-id"], "u/net");
    assert_eq!(reasons(&a), ["publisher_not_read"], "{a}");
    let a = uses(&["u/*", "q/net-id"], "u/other");
    assert!(reasons(&a).is_empty(), "{a}");
    let a = uses(&["u/*", "q/pom-artifact", "q/pom-group"], "u/pom");
    let h = hint(&a, "publisher_not_read").unwrap();
    assert!(h.starts_with("2 manifest(s) (maven 2)"), "{h}");

    let see = |b: &Built| core_on(b, &b.graph, &["u/*"], Arm::Full);
    let (all, few) = (see(&with), see(&without));
    let mut calls: Vec<(&str, Value)> = Vec::new();
    for (id, _, _, may, not) in COMPUTED_NAMES {
        calls.push(("lf_deps_publishes", json!({"repo": id})));
        for c in [may, not] {
            calls.push(("lf_deps_resolve", json!({"coordinate": c})));
            calls.push(("lf_deps_dependents", json!({"coordinate": c})));
        }
    }
    for r in ["u/net", "u/other", "u/pom"] {
        calls.push(("lf_deps_publishes", json!({"repo": r})));
        calls.push(("lf_deps_dependencies", json!({"repo": r})));
    }
    for (tool, args) in calls {
        let [x, y] = [&all, &few].map(|core| {
            let a = ask(core, tool, args.clone());
            match a["ok"]["snapshot"].as_str() {
                Some(token) => a.to_string().replace(token, "<snapshot>"),
                None => a.to_string(),
            }
        });
        assert_eq!(x, y, "{tool} {args}");
        assert!(!x.contains("computed_name") && !x.contains("publisher_not_read"));
    }
}

/// A copy of the graph as an earlier version of the parsers wrote it.
fn older(f: &Built) -> PathBuf {
    let old = fixture_dir().join("older.db");
    std::fs::copy(&f.graph, &old).unwrap();
    let conn = rusqlite::Connection::open(&old).unwrap();
    let n = conn
        .execute(
            "UPDATE meta SET value = '5' WHERE key = 'bf_resolver_version'",
            [],
        )
        .unwrap();
    assert_eq!(n, 1);
    // It did not note a file that it could not read in full.
    conn.execute(
        "DELETE FROM diagnostic WHERE message LIKE 'not read in full%'",
        [],
    )
    .unwrap();
    old
}

/// A claim is not settled over a graph that may lack a declaration without
/// saying so: neither "nothing declares it" nor "every version is".
#[test]
fn a_claim_over_an_older_graph_is_not_settled() {
    let dir = fixture_dir();
    let pom = |body: &str| {
        format!(
            "<project><groupId>org.ex</groupId><artifactId>app</artifactId><version>1</version>{body}</project>"
        )
    };
    let modules = pom("<packaging>pom</packaging><modules><module>${m}</module></modules>");
    let uses = pom(
        "<dependencies><dependency><groupId>org.ex</groupId><artifactId>left</artifactId><version>1.0</version></dependency></dependencies>",
    );
    let b = build(
        &dir,
        vec![
            repo(&dir, "v/modules", &[("pom.xml", modules.as_str())]),
            repo(&dir, "v/uses", &[("pom.xml", uses.as_str())]),
            repo(&dir, "v/plain", &[("pom.xml", pom("").as_str())]),
        ],
    );
    let old = older(&b);
    let ask_one = |graph: &Path, arm, repo: &str, kind: &str, subject: Value| {
        let core = core_on(&b, graph, &[repo], arm);
        let claim = json!({"kind": kind, "repo": repo, "subject": subject});
        let a = ask(&core, "verify_claims", json!({"claims": [claim]}));
        let r = &a["ok"]["results"][0];
        let of = |k: &str| r[k].as_str().unwrap_or_else(|| panic!("{a}")).to_string();
        (of("verdict"), of("reason_code"), of("reason"), a)
    };
    let left = "maven:org.ex:left";
    let direct = json!({"coordinate": left, "via": "direct"});
    let outside = json!({"coordinate": format!("{left}@[2.0,)"), "via": "direct"});
    let published = json!({"coordinate": "maven:org.ex:other"});
    let exposed = json!({"publication": "maven:org.ex:app", "dependency": left});
    for (repo, kind, subject) in [
        ("v/modules", "depends_on", &direct),
        ("v/plain", "depends_on", &direct),
        ("v/uses", "depends_on", &outside),
        ("v/plain", "publishes", &published),
        ("v/plain", "exposes", &exposed),
    ] {
        let (verdict, code, reason, a) = ask_one(&old, Arm::Full, repo, kind, subject.clone());
        assert_eq!(
            (verdict.as_str(), code.as_str()),
            ("unverifiable", "model_incomplete"),
            "{repo} {kind}: {a}"
        );
        assert!(reason.contains("rebuilt"), "{reason}");
        assert_eq!(reasons(&a), ["dep_graph_outdated"], "{a}");
        // The arms whose answers are frozen say what they said.
        let (.., frozen) = ask_one(&old, Arm::Deps1Verify, repo, kind, subject.clone());
        assert!(!frozen.to_string().contains("rebuilt"), "{frozen}");
    }
    // One row that settles the claim still does, and the answer says what
    // it rests on.
    let (verdict, .., a) = ask_one(&old, Arm::Full, "v/uses", "depends_on", direct.clone());
    assert_eq!(verdict, "supported", "{a}");
    assert_eq!(reasons(&a), ["dep_graph_outdated"], "{a}");
    // A graph of this version settles what it can.
    let (verdict, .., a) = ask_one(&b.graph, Arm::Full, "v/plain", "depends_on", direct.clone());
    assert_eq!(verdict, "contradicted", "{a}");
    assert!(reasons(&a).is_empty(), "{a}");
    let (verdict, .., a) = ask_one(&b.graph, Arm::Full, "v/modules", "depends_on", direct);
    assert_eq!(verdict, "unverifiable", "{a}");
}

/// The arms whose answers are frozen have none of these entries.
#[test]
fn frozen_arms_have_no_new_entry() {
    const NEW: &[&str] = &[
        "manifest_not_read",
        "computed_dependency",
        "parent_not_read",
        "inherited_not_listed",
        "computed_name",
        "publisher_not_read",
        "build_fact_missing",
        "dep_graph_outdated",
    ];
    let f = fixture();
    for (repo, c, ..) in CASES.iter().chain(FACTS) {
        let core = core_on(f, &f.graph, &[repo], Arm::Deps1);
        for (tool, args) in direct(repo, c) {
            let a = ask(&core, tool, args).to_string();
            for new in NEW {
                assert!(!a.contains(new), "{repo} {tool}: {a}");
            }
        }
    }
}

/// A direct row outside the range does not settle "no version is in it"
/// while a file may declare one more: one that was not read, one with a
/// computed name, and a parent that hands dependencies down or is not known.
#[test]
fn a_claim_on_a_version_waits_for_a_file_that_may_declare_another() {
    const LEFT_1: &str = "<dependencies><dependency><groupId>org.ex</groupId><artifactId>left</artifactId><version>1.0</version></dependency></dependencies>";
    const COMPUTED: &str = "<dependencies><dependency><groupId>org.ex</groupId><artifactId>left</artifactId><version>1.0</version></dependency><dependency><groupId>org.ex</groupId><artifactId>${undef}</artifactId><version>1.0</version></dependency></dependencies>";
    let dir = fixture_dir();
    let pom = |parent: &str, name: &str, body: &str| {
        let parent = match parent {
            "" => "<groupId>org.up</groupId><version>1</version>".to_string(),
            p => format!(
                "<parent><groupId>org.up</groupId><artifactId>{p}</artifactId><version>1</version><relativePath/></parent>"
            ),
        };
        format!("<project>{parent}<artifactId>{name}</artifactId>{body}</project>")
    };
    let (whole, computed) = (pom("", "whole", LEFT_1), pom("", "computed", COMPUTED));
    let (child, plain) = (pom("hands", "child", LEFT_1), pom("bare", "plain", LEFT_1));
    // `1.0.0` alone is a minimum for NuGet, `[1.0.0]` that version.
    let app = |version: &str| {
        format!(
            "<Project><ItemGroup><PackageReference Include=\"Left\" Version=\"{version}\" /></ItemGroup></Project>"
        )
    };
    let (exact, least) = (app("[1.0.0]"), app("1.0.0"));
    let b = build(
        &dir,
        vec![
            repo_with(&dir, "v/whole", &whole),
            repo_with(&dir, "v/computed", &computed),
            repo_with(&dir, "v/child", &child),
            repo_with(&dir, "v/plain", &plain),
            repo_with(&dir, "z/hands", &pom("", "hands", LEFT_1)),
            repo_with(&dir, "z/bare", &pom("", "bare", "")),
            repo(
                &dir,
                "v/test",
                &[("pom.xml", &whole), ("tests/a/pom.xml", "<project>\n")],
            ),
            repo(
                &dir,
                "v/npm",
                &[("pom.xml", &whole), ("package.json", "{\n")],
            ),
            repo(
                &dir,
                "v/props",
                &[
                    ("App.csproj", &exact),
                    ("Directory.Build.props", "<Project>\n"),
                ],
            ),
            repo(
                &dir,
                "v/least",
                &[
                    ("App.csproj", &least),
                    ("Directory.Build.props", "<Project>\n"),
                ],
            ),
        ],
    );
    let claim = |arm, rules: &[&str], repo: &str, c: &str| {
        let core = core_on(&b, &b.graph, rules, arm);
        let subject = json!({"coordinate": format!("{c}@[9.0,)"), "via": "direct"});
        let claim = json!({"kind": "depends_on", "repo": repo, "subject": subject});
        let a = ask(&core, "verify_claims", json!({"claims": [claim]}));
        let r = &a["ok"]["results"][0];
        let of = |k: &str| r[k].as_str().unwrap_or_else(|| panic!("{a}")).to_string();
        (of("reason_code"), of("reason"), r["evidence"].to_string())
    };
    for (repo, more, c, file) in [
        ("v/whole", None, LEFT, None),
        // What another repository has does not matter.
        ("v/whole", Some("v/computed"), LEFT, None),
        ("v/computed", None, LEFT, Some("pom.xml")),
        ("v/child", None, LEFT, Some("pom.xml")),
        ("v/child", Some("z/hands"), LEFT, Some("pom.xml")),
        ("v/plain", None, LEFT, Some("pom.xml")),
        ("v/plain", Some("z/bare"), LEFT, None),
        ("v/test", None, LEFT, Some("tests/a/pom.xml")),
        // Nor what an npm package declares.
        ("v/npm", None, LEFT, None),
        ("v/props", None, NET, Some("Directory.Build.props")),
    ] {
        let rules: Vec<&str> = std::iter::once(repo).chain(more).collect();
        let (code, why, evidence) = claim(Arm::Full, &rules, repo, c);
        match file {
            None => assert_eq!(code, "fact_outside", "{rules:?}: {why}"),
            Some(file) => {
                let at = format!("{repo}@main:{file}");
                assert_eq!(code, "model_incomplete", "{rules:?}: {why}");
                assert!(why.contains("may declare more"), "{rules:?}: {why}");
                assert!(evidence.contains(&at), "{rules:?}: {evidence}");
            }
        }
        let (code, ..) = claim(Arm::Deps1Verify, &rules, repo, c);
        assert_eq!(code, "fact_outside", "{rules:?}");
    }
    // The row itself leaves it open, whatever other files say.
    for arm in [Arm::Full, Arm::Deps1Verify] {
        assert_eq!(claim(arm, &["v/least"], "v/least", NET).0, "fact_maybe");
    }
}

/// A POM names a package by a property that nothing defines: the package can
/// be the claimed one.
#[test]
fn a_claim_beside_an_undefined_name_is_not_contradicted() {
    let dir = fixture_dir();
    let pom = |artifact: &str| {
        format!(
            "<project><groupId>org.ex</groupId><artifactId>app</artifactId><version>1</version><dependencies><dependency><groupId>org.ex</groupId><artifactId>{artifact}</artifactId><version>1</version></dependency></dependencies></project>"
        )
    };
    let b = build(
        &dir,
        vec![
            repo_with(&dir, "v/undefined", &pom("${undef}")),
            repo_with(&dir, "v/defined", &pom("right")),
        ],
    );
    let verdict = |arm, repo: &str, rules: &[&str]| {
        let core = core_on(&b, &b.graph, rules, arm);
        let subject = json!({"coordinate": LEFT, "via": "direct"});
        let claim = json!({"kind": "depends_on", "repo": repo, "subject": subject});
        let a = ask(&core, "verify_claims", json!({"claims": [claim]}));
        let r = &a["ok"]["results"][0];
        (
            r["verdict"].as_str().unwrap().to_string(),
            r["reason"].as_str().unwrap().to_string(),
        )
    };
    let (v, why) = verdict(Arm::Full, "v/undefined", &["v/undefined"]);
    assert_eq!(v, "unverifiable", "{why}");
    assert!(why.contains("v/undefined@main:pom.xml"), "{why}");
    let (_, frozen) = verdict(Arm::Deps1Verify, "v/undefined", &["v/undefined"]);
    assert!(!frozen.contains("may declare more"), "{frozen}");
    // Another repository does not matter, seen or not.
    for rules in [&["v/defined"][..], &["v/*"]] {
        let (v, why) = verdict(Arm::Full, "v/defined", rules);
        assert_eq!(v, "contradicted", "{why}");
    }
}

/// What a POM inherits from a parent in another repository has a row there
/// only, also when it is a parent of the parent that declares it. A parent
/// that hands nothing down is nothing to disclose, and one above it that the
/// caller cannot see counts as one that is nowhere.
#[test]
fn inherited_dependencies_are_disclosed() {
    const HANDS: &str = "<dependencies><dependency><groupId>org.ex</groupId><artifactId>left</artifactId><version>1</version></dependency></dependencies>";
    const TOOL: &str = "<build><plugins><plugin><groupId>org.ex</groupId><artifactId>tool</artifactId></plugin></plugins></build>";
    let dir = fixture_dir();
    let pom = |name: &str, parent: &str, body: &str| {
        let parent = match parent {
            "" => "<groupId>org.up</groupId><version>1</version>".to_string(),
            p => format!(
                "<parent><groupId>org.up</groupId><artifactId>{p}</artifactId><version>1</version><relativePath/></parent>"
            ),
        };
        format!(
            "<project>{parent}<artifactId>{name}</artifactId><packaging>pom</packaging>{body}</project>"
        )
    };
    let b = build(
        &dir,
        vec![
            repo_with(&dir, "w/child", &pom("child", "hands", "")),
            repo_with(&dir, "w/grandchild", &pom("grandchild", "between", "")),
            repo_with(&dir, "w/plain", &pom("plain", "bare", "")),
            repo_with(&dir, "z/hands", &pom("hands", "", HANDS)),
            repo_with(&dir, "z/between", &pom("between", "hands", "")),
            repo_with(&dir, "z/bare", &pom("bare", "", TOOL)),
        ],
    );
    let said = |rules: &[&str], repo: &str| {
        let core = core_on(&b, &b.graph, rules, Arm::Deps);
        let a = ask(&core, "lf_deps_dependencies", json!({"repo": repo}));
        (reasons(&a), a)
    };
    let all = &["w/*", "z/*"][..];
    for (repo, parent) in [
        ("w/child", "org.up:hands:1"),
        ("w/grandchild", "org.up:between:1"),
    ] {
        let (r, a) = said(all, repo);
        assert_eq!(r, ["inherited_not_listed"], "{a}");
        let h = hint(&a, "inherited_not_listed").unwrap();
        assert!(
            h.ends_with(&format!(": {repo}@main:pom.xml ({parent})")),
            "{h}"
        );
        // Who sees no parent gets the answer of one that is nowhere.
        let (r, a) = said(&[repo], repo);
        assert_eq!(r, ["parent_not_read"], "{a}");
    }
    let (r, a) = said(all, "w/plain");
    assert!(r.is_empty(), "{a}");
    // Only the one between is seen: what is above it is not known.
    let (r, a) = said(&["w/grandchild", "z/between"], "w/grandchild");
    assert_eq!(r, ["parent_not_read"], "{a}");
    assert!(!a.to_string().contains("hands"), "{a}");
}

/// Only the POM that names a parent elsewhere is told of it: not a module
/// below it, whose parent is in the repository, nor one that imports a BOM.
#[test]
fn a_parent_elsewhere_is_said_of_the_pom_that_names_it() {
    let dir = fixture_dir();
    let root = "<project><parent><groupId>org.up</groupId><artifactId>up</artifactId><version>1</version><relativePath/></parent><artifactId>root</artifactId><packaging>pom</packaging><modules><module>a</module></modules></project>";
    let child = "<project><parent><groupId>org.up</groupId><artifactId>root</artifactId><version>1</version></parent><artifactId>a</artifactId></project>";
    let bom = "<project><groupId>org.ex</groupId><artifactId>b</artifactId><version>1</version><dependencyManagement><dependencies><dependency><groupId>org.ex</groupId><artifactId>bom</artifactId><version>1</version><type>pom</type><scope>import</scope></dependency></dependencies></dependencyManagement></project>";
    let files = [("pom.xml", root), ("a/pom.xml", child), ("b/pom.xml", bom)];
    let b = build(&dir, vec![repo(&dir, "w/tree", &files)]);
    let core = core_on(&b, &b.graph, &["w/tree"], Arm::Deps);
    let a = ask(&core, "lf_deps_dependencies", json!({"repo": "w/tree"}));
    assert_eq!(reasons(&a), ["parent_not_read"], "{a}");
    let h = hint(&a, "parent_not_read").unwrap();
    assert!(h.starts_with("1 POM(s)"), "{h}");
    assert!(h.ends_with(": w/tree@main:pom.xml (org.up:up:1)"), "{h}");
}

/// Parents that name each other are followed once.
#[test]
fn a_circle_of_parents_ends() {
    let dir = fixture_dir();
    let pom = |name: &str, parent: &str| {
        format!(
            "<project><parent><groupId>org.up</groupId><artifactId>{parent}</artifactId><version>1</version><relativePath/></parent><artifactId>{name}</artifactId><packaging>pom</packaging></project>"
        )
    };
    let b = build(
        &dir,
        vec![
            repo_with(&dir, "w/one", &pom("one", "two")),
            repo_with(&dir, "w/two", &pom("two", "one")),
        ],
    );
    let core = core_on(&b, &b.graph, &["w/*"], Arm::Deps);
    let a = ask(&core, "lf_deps_dependencies", json!({"repo": "w/one"}));
    assert!(reasons(&a).is_empty(), "{a}");
}

/// An answer about one module names the files that its build can read, and no
/// file of another module: neither more nor less.
#[test]
fn a_named_module_is_told_of_no_other_module() {
    type Asked = &'static [(&'static str, &'static [&'static str])];
    const OPEN: &str = r#"{"dependencies": {"x": "catalog:"}}"#;
    const READ: &str = "from setuptools import setup\nsetup(name='a', install_requires=read())\n";
    const PROJECT: &str = "<Project><Import Project=\"$(X).props\" /></Project>";
    const REPOS: &[(&str, Files, Asked)] = &[
        (
            "w/npm",
            &[
                ("a/package.json", OPEN),
                ("b/package.json", "{}"),
                ("b/c/package.json", OPEN),
                ("o/pnpm-workspace.yaml", "packages: *all\n"),
                ("o/d/package.json", "{}"),
            ],
            &[
                ("a/package.json", &["a/package.json"]),
                ("b/package.json", &[]),
                ("b", &[]),
                ("b/c/package.json", &["b/c/package.json"]),
                ("o/d/package.json", &["o/pnpm-workspace.yaml"]),
            ],
        ),
        (
            "w/python",
            &[
                ("a/setup.py", READ),
                (
                    "b/setup.py",
                    "from setuptools import setup\nsetup(name='b')\n",
                ),
                ("c/requirements.txt", "-r gone.txt\n"),
            ],
            &[
                ("a/setup.py", &["a/setup.py", "c/requirements.txt"]),
                ("b/setup.py", &["c/requirements.txt"]),
            ],
        ),
        (
            "w/net",
            &[
                ("n/A.csproj", PROJECT),
                ("n/B.csproj", "<Project />"),
                ("eng/Shared.props", PROJECT),
                ("tests/x/Shared.props", PROJECT),
                (
                    "m/C.csproj",
                    "<Project><Import Project=\"../eng/Shared.props\" /><Import Project=\"../tests/x/Shared.props\" /></Project>",
                ),
            ],
            &[
                ("n/A.csproj", &["n/A.csproj", "eng/Shared.props"]),
                ("n/B.csproj", &["eng/Shared.props"]),
                ("n", &["n/A.csproj", "eng/Shared.props"]),
            ],
        ),
    ];
    let dir = fixture_dir();
    let made = REPOS.iter().map(|(id, files, _)| repo(&dir, id, files));
    let b = build(&dir, made.collect());
    for (id, files, asked) in REPOS {
        let core = core_on(&b, &b.graph, &[id], Arm::Deps);
        for (module, want) in *asked {
            let args = json!({"repo": id, "module": module});
            let a = ask(&core, "lf_deps_build_facts", args);
            let h = hint(&a, "computed_dependency").unwrap_or_default();
            let named: Vec<&str> = files
                .iter()
                .map(|(p, _)| *p)
                .filter(|p| h.contains(&format!("@main:{p}")))
                .collect();
            assert_eq!(named, *want, "{module}: {a}");
        }
    }
}

/// The files with a missing fact are looked up for a ref the caller sees.
#[test]
fn a_missing_fact_of_a_hidden_ref_is_not_looked_up() {
    use lanternfish_deps::facts::{indirect, manifests};
    use lanternfish_deps::query::Visible;
    let f = fixture();
    let conn = rusqlite::Connection::open(&f.graph).unwrap();
    let main = "refs/heads/main".to_string();
    let found = |vis: &Visible| {
        let q = indirect::Query::default();
        let at = ("f/add", main.as_str());
        manifests::without_fact(&conn, at, &q, None, vis).unwrap()
    };
    assert_eq!(found(&Visible::All).files.len(), 1);
    let other = [("f/several".to_string(), main.clone())];
    assert!(
        found(&Visible::Refs(other.into_iter().collect()))
            .files
            .is_empty()
    );
}

/// A name that is no package, and a project that the build does not have, hide
/// no package. A computed one in a script that others apply is said of both.
#[test]
fn a_row_without_a_name_is_told_from_one_that_names_nothing() {
    let dir = fixture_dir();
    let java = "plugins { id 'java' }\ndependencies {\n    implementation ";
    let malformed = format!("{java}'org.ex:le ft:1.0'\n}}\n");
    let gone = format!("{java}project(':gone')\n}}\n");
    let convention = format!("{java}\"org.ex:${{undef}}:1.0\"\n}}\n");
    let script = "buildSrc/src/main/groovy/org.ex.java.gradle";
    let b = build(
        &dir,
        vec![
            repo(
                &dir,
                "k/malformed",
                &[SETTINGS, ("build.gradle", &malformed)],
            ),
            repo(&dir, "k/gone", &[SETTINGS, ("build.gradle", &gone)]),
            repo(
                &dir,
                "k/convention",
                &[
                    SETTINGS,
                    ("build.gradle", "plugins { id 'org.ex.java' }\n"),
                    (script, &convention),
                ],
            ),
        ],
    );
    let ask_wide = |r: &str| {
        let core = core_on(&b, &b.graph, &[r], Arm::Deps);
        let args = json!({"repo": r, "include_nonprimary": true});
        ask(&core, "lf_deps_dependencies", args)
    };
    for r in ["k/malformed", "k/gone"] {
        let a = ask_wide(r);
        assert!(hint(&a, "computed_dependency").is_none(), "{a}");
    }
    let h = hint(&ask_wide("k/convention"), "computed_dependency").unwrap();
    assert!(h.contains("k/convention@main:build.gradle"), "{h}");
    assert!(h.contains(&format!("k/convention@main:{script}")), "{h}");
}

/// The parent is named as the POM writes it, with what settles the answer;
/// and nothing tells a parent that a hidden repository has from one that is
/// nowhere.
#[test]
fn a_parent_that_is_not_read_is_named() {
    let dir = fixture_dir();
    let child = |repo: &str, version: &str| {
        let pom = format!(
            "<project><parent><groupId>org.up</groupId><artifactId>up</artifactId><version>{version}</version><relativePath/></parent><artifactId>app</artifactId></project>"
        );
        repo_with(&dir, repo, &pom)
    };
    let up = "<project><groupId>org.up</groupId><artifactId>up</artifactId><version>1.0</version><packaging>pom</packaging></project>";
    let long = "9".repeat(5000);
    let with = build(
        &dir,
        vec![
            child("w/app", "1.0"),
            child("w/computed", "${up}\n"),
            child("w/long", &long),
            repo_with(&dir, "z/up", up),
        ],
    );
    let bare = fixture_dir();
    let without = build(&bare, {
        let pom = "<project><parent><groupId>org.up</groupId><artifactId>up</artifactId><version>1.0</version><relativePath/></parent><artifactId>app</artifactId></project>";
        vec![repo_with(&bare, "w/app", pom)]
    });
    let parent = |b: &Built, rules: &[&str], r: &str| {
        let core = core_on(b, &b.graph, rules, Arm::Deps);
        ask(&core, "lf_deps_dependencies", json!({"repo": r}))
    };
    let a = parent(&with, &["w/app"], "w/app");
    let h = hint(&a, "parent_not_read").unwrap();
    assert!(h.ends_with(": w/app@main:pom.xml (org.up:up:1.0)"), "{h}");
    assert!(
        h.contains("add the repository that publishes the parent"),
        "{h}"
    );
    let bare_hint = hint(&parent(&without, &["w/app"], "w/app"), "parent_not_read");
    assert_eq!(Some(h), bare_hint);
    let h = hint(
        &parent(&with, &["w/computed"], "w/computed"),
        "parent_not_read",
    )
    .unwrap();
    assert!(h.ends_with("(org.up:up:${up})"), "{h}");
    let h = hint(&parent(&with, &["w/long"], "w/long"), "parent_not_read").unwrap();
    assert!(h.ends_with("9...)") && h.len() < 1000, "{h}");
    // Who sees the parent has nothing to settle.
    let a = parent(&with, &["w/app", "z/up"], "w/app");
    assert!(hint(&a, "parent_not_read").is_none(), "{a}");
}

/// A repository whose one file is a POM.
fn repo_with(dir: &Path, id: &str, pom: &str) -> RepoEntry {
    repo(dir, id, &[("pom.xml", pom)])
}

/// Over every layout here: a caller gets the same bytes whether or not the
/// graph and the index hold repositories the caller cannot see.
#[test]
fn a_hidden_repository_changes_no_byte() {
    let f = fixture();
    let shards = 8usize;
    let cases: Vec<_> = CASES.iter().chain(FACTS).collect();
    let part = cases.len().div_ceil(shards);
    std::thread::scope(|s| {
        for mine in cases.chunks(part) {
            s.spawn(move || {
                let dir = fixture_dir();
                let made = mine.iter().map(|(id, _, files, _)| repo(&dir, id, files));
                let alone = build(&dir, made.collect());
                let seen: Vec<&str> = mine.iter().map(|(id, ..)| *id).collect();
                let all = core_on(f, &f.graph, &seen, Arm::Full);
                let few = core_on(&alone, &alone.graph, &seen, Arm::Full);
                for (repo, c, ..) in mine {
                    let claim = json!({"kind": "depends_on", "repo": repo, "subject": {"coordinate": c}});
                    let more = [
                        ("lf_deps_impact", json!({"repo": repo})),
                        (
                            "lf_deps_dependents",
                            json!({"coordinate": c, "include_transitive": true, "include_nonprimary": true}),
                        ),
                        ("verify_claims", json!({"claims": [claim]})),
                    ];
                    for (tool, args) in direct(repo, c).into_iter().chain(more) {
                        let [x, y] = [&all, &few].map(|core| {
                            let a = ask(core, tool, args.clone());
                            // The token of the snapshot names the build.
                            let token = a["ok"]["snapshot"].as_str().unwrap();
                            a.to_string().replace(token, "<snapshot>")
                        });
                        assert_eq!(x, y, "{repo} {tool}");
                    }
                }
            });
        }
    });
}

/// An older graph lacks notes that newer ones have, so no answer over it is
/// complete.
#[test]
fn an_answer_over_an_older_graph_says_to_rebuild_it() {
    let f = fixture();
    let old = older(f);
    let core = core_on(f, &old, &["k/healthy"], Arm::Deps);
    for (tool, args) in direct("k/healthy", "npm:left")
        .into_iter()
        .chain([("lf_deps_impact", json!({"repo": "k/healthy"}))])
    {
        let a = ask(&core, tool, args.clone());
        // An answer that shows build facts also says that it does without.
        let facts = matches!(
            tool,
            "lf_deps_dependents"
                | "lf_deps_dependencies"
                | "lf_deps_impact"
                | "lf_deps_build_facts"
                | "lf_deps_resolved_versions"
        );
        let mut said = reasons(&a);
        said.sort();
        let want = ["build_facts_not_computed", "dep_graph_outdated"];
        assert_eq!(said, want[usize::from(!facts)..], "{tool}: {a}");
        let new = core_on(f, &f.graph, &["k/healthy"], Arm::Deps);
        assert!(reasons(&ask(&new, tool, args.clone())).is_empty(), "{tool}");
        let frozen = core_on(f, &old, &["k/healthy"], Arm::Deps1);
        assert!(!ask(&frozen, tool, args).to_string().contains("outdated"));
    }
}

/// No parser reads Bazel files, so "no row" says nothing: a question about a
/// Bazel module is refused, and a claim on one is not settled. The frozen arms
/// answer as they did.
#[test]
fn a_question_about_a_bazel_module_is_refused() {
    let dir = fixture_dir();
    let files: Files = &[(
        "MODULE.bazel",
        "bazel_dep(name = \"rules_foo\", version = \"1\")\n",
    )];
    let f = build(&dir, vec![repo(&dir, "x/bazel", files)]);
    let c = "bazel:rules_foo";
    let calls = [
        ("lf_deps_dependents", json!({"coordinate": c})),
        ("lf_deps_resolve", json!({"coordinate": c})),
        ("lf_deps_resolved_versions", json!({"coordinate": c})),
        (
            "lf_deps_build_facts",
            json!({"repo": "x/bazel", "coordinate": c}),
        ),
    ];
    for (tool, args) in &calls {
        let new = ask(
            &core_on(&f, &f.graph, &["x/bazel"], Arm::Deps),
            tool,
            args.clone(),
        );
        assert_eq!(
            new["err"]["error"]["code"],
            json!("invalid_argument"),
            "{tool}: {new}"
        );
        let text = new["err"].to_string();
        assert!(text.contains("Bazel files are not read"), "{text}");
        assert!(text.contains("search_code"), "{text}");
        // The same for one who sees nothing of it.
        let none = ask(
            &core_on(&f, &f.graph, &["x/none"], Arm::Deps),
            tool,
            args.clone(),
        );
        if args.get("repo").is_none() {
            assert_eq!(new, none);
        }
        let old = ask(
            &core_on(&f, &f.graph, &["x/bazel"], Arm::Deps1),
            tool,
            args.clone(),
        );
        assert_eq!(old["ok"]["complete"], json!(true), "{tool}: {old}");
    }
    let core = core_on(&f, &f.graph, &["x/bazel"], Arm::Deps);
    for (kind, subject) in [
        ("depends_on", json!({"coordinate": c})),
        ("depends_on", json!({"coordinate": c, "via": "direct"})),
        ("publishes", json!({"coordinate": c})),
        (
            "exposes",
            json!({"publication": c, "dependency": "npm:left"}),
        ),
        (
            "exposes",
            json!({"publication": "npm:left", "dependency": c}),
        ),
        (
            "resolved_version_in_range",
            json!({"coordinate": c, "range": "1"}),
        ),
    ] {
        let args = json!({"claims": [{"repo": "x/bazel", "kind": kind, "subject": subject}]});
        let a = ask(&core, "verify_claims", args);
        let r = &a["ok"]["results"][0];
        assert_eq!(r["verdict"], json!("unverifiable"), "{kind}: {a}");
    }
}

/// The version number of a package from git is not judged against a range as
/// if the registry's package had it: the row stays, and is not certain.
#[test]
fn a_package_from_git_is_neither_inside_nor_outside_a_range() {
    let dir = fixture_dir();
    let py = "[project]\nname = \"app\"\ndependencies = [\"left>=1\", \"plain\"]\n\n[tool.uv.sources]\nleft = { git = \"https://h.test/o/left\" }\n";
    let lock = r#"version = 1

[[package]]
name = "left"
version = "1.2.0"
source = { git = "https://h.test/o/left#abc" }
dependencies = [{ name = "deep" }]

[[package]]
name = "deep"
version = "1.2.0"
source = { git = "https://h.test/o/deep#abc" }

[[package]]
name = "plain"
version = "1.2.0"
source = { registry = "https://pypi.org/simple" }
"#;
    let files = [("pyproject.toml", py), ("uv.lock", lock)];
    let f = build(&dir, vec![repo(&dir, "x/app", &files)]);
    let core = core_on(&f, &f.graph, &["x/app"], Arm::Deps);
    for (name, from) in [("left", true), ("deep", true), ("plain", false)] {
        let c = format!("pypi:{name}");
        for range in [">=1", ">=2"] {
            let args = json!({"coordinate": c, "range": range, "outside": true});
            let a = ask(&core, "lf_deps_resolved_versions", args);
            assert_eq!(a["ok"]["complete"], json!(true), "{a}");
            let rows = &a["ok"]["results"]["rows"];
            let want = match (from, range) {
                (true, _) => "maybe",
                (false, ">=1") => "inside",
                (false, _) => "outside",
            };
            assert_eq!(rows[want], json!(1), "{name} {range}: {a}");
            assert_eq!(a.to_string().contains("git+https://h.test/o/"), from, "{a}");

            let args = json!({"coordinate": c, "version_range": range, "include_transitive": true});
            let a = ask(&core, "lf_deps_dependents", args);
            let row = &a["ok"]["results"]["results"][0];
            assert_eq!(row.is_null(), !from && range == ">=2", "{a}");
            if from {
                assert_eq!(row["version_unknown"], json!(true), "{a}");
                assert_eq!(
                    row["locked"][0]["value"],
                    json!(format!("1.2.0 @ git+https://h.test/o/{name}#abc"))
                );
            }
        }
    }
}

/// Whether a project has what a block declares for the projects that a filter
/// lets through is not known when the filter is not read. No tool confirms
/// such a use, that of another project of the build included, and none says
/// that there is no use. Without the filter each of them does confirm it.
#[test]
fn what_an_unread_filter_decides_is_confirmed_by_no_tool() {
    const PUBLISHES: &str = "plugins { `java-library`; `maven-publish` }\n";
    let settings = "rootProject.name = \"r\"\ninclude(\"a\", \"b\")\n";
    let lib = "plugins { `java-library`; `maven-publish` }\ngroup = \"g\"\nversion = \"1\"\n";
    let root = |over: &str| {
        format!(
            "allprojects {{\n    group = \"x\"\n    version = \"1\"\n}}\nconfigure({over}) {{\n    dependencies {{\n        add(\"api\", \"g:v:1\")\n        add(\"api\", project(\":b\"))\n    }}\n}}\n"
        )
    };
    for (over, sure) in [
        ("subprojects", true),
        ("subprojects.filter { it.name in listed }", false),
    ] {
        let dir = fixture_dir();
        let root = root(over);
        let app = [
            ("settings.gradle.kts", settings),
            ("build.gradle.kts", root.as_str()),
            ("a/build.gradle.kts", PUBLISHES),
            ("b/build.gradle.kts", PUBLISHES),
        ];
        let v = [
            ("settings.gradle.kts", "rootProject.name = \"v\"\n"),
            ("build.gradle.kts", lib),
        ];
        let top = [
            ("settings.gradle.kts", "rootProject.name = \"top\"\n"),
            (
                "build.gradle.kts",
                "plugins { `java-library` }\ndependencies { api(\"x:a:1\") }\n",
            ),
        ];
        let f = build(
            &dir,
            vec![
                repo(&dir, "x/app", &app),
                repo(&dir, "x/top", &top),
                repo(&dir, "x/v", &v),
            ],
        );
        let core = core_on(&f, &f.graph, &["x/app", "x/top", "x/v"], Arm::Deps);
        let mark = if sure { Value::Null } else { json!(true) };

        // verify_claims.
        let direct = |c: &str| json!({"coordinate": c, "via": "direct"});
        let exposes = |c: &str| json!({"publication": "maven:x:a", "dependency": c});
        for (at, kind, subject) in [
            ("x/app", "depends_on", direct("maven:g:v")),
            ("x/app", "depends_on", direct("maven:x:b")),
            ("x/app", "exposes", exposes("maven:g:v")),
            ("x/app", "exposes", exposes("maven:x:b")),
            (
                "x/top",
                "depends_on",
                json!({"coordinate": "maven:g:v", "via": "transitive"}),
            ),
        ] {
            let args = json!({"claims": [{"repo": at, "kind": kind, "subject": subject}]});
            let a = ask(&core, "verify_claims", args);
            // What the artifact says of a row of the root script is not
            // settled in either case, for another reason.
            let direct = subject["via"] == json!("direct");
            let want = match sure && direct {
                true => "supported",
                false => "unverifiable",
            };
            let got = &a["ok"]["results"][0];
            assert_eq!(got["verdict"], json!(want), "{over} {kind} {subject}: {a}");
            let said = got.to_string().contains("has it needs evaluation");
            assert_eq!(said, !sure, "{over} {kind} {subject}: {a}");
        }
        // The version of what may not be used is never in a range for certain,
        // and never outside one.
        for range in ["[1,2)", "[5,6)"] {
            let subject = json!({"coordinate": "maven:g:v", "range": range});
            let args = json!({"claims": [
                {"repo": "x/app", "kind": "resolved_version_in_range", "subject": subject}
            ]});
            let a = ask(&core, "verify_claims", args);
            let got = &a["ok"]["results"][0]["verdict"];
            assert_eq!(got, &json!("unverifiable"), "{over} {range}: {a}");
            if !sure {
                let args = json!({"coordinate": "maven:g:v", "range": range, "outside": true});
                let a = ask(&core, "lf_deps_resolved_versions", args);
                let rows = &a["ok"]["results"]["rows"];
                assert_eq!(rows["inside"], json!(0), "{a}");
                assert_eq!(rows["outside"], json!(0), "{a}");
                assert_ne!(rows["maybe"], json!(0), "{a}");
            }
        }

        // The rows are listed with the mark, in the text too.
        for (c, range) in [
            ("maven:g:v", None),
            ("maven:g:v", Some("[1,2)")),
            ("maven:x:b", None),
        ] {
            let mut args = json!({"coordinate": c});
            if let Some(r) = range {
                args["version_range"] = json!(r);
            }
            let a = ask(&core, "lf_deps_dependents", args);
            let rows = a["ok"]["results"]["results"].as_array().unwrap();
            assert!(!rows.is_empty(), "{over} {c}: {a}");
            for r in rows {
                assert_eq!(r["use_unknown"], mark, "{over} {c}: {a}");
                if !sure && range.is_some() {
                    assert_eq!(r["version_unknown"], json!(true), "{a}");
                }
            }
            assert_eq!(a["text"].to_string().contains("use_unknown"), !sure, "{a}");
        }

        // So are the repositories that come after such a row.
        let a = ask(&core, "lf_deps_impact", json!({"repo": "x/v"}));
        let rows = a["ok"]["results"]["results"].as_array().unwrap();
        let repos: Vec<&Value> = rows.iter().map(|r| &r["repo"]).collect();
        assert_eq!(repos, [&json!("x/app"), &json!("x/top")], "{a}");
        for r in rows {
            assert_eq!(r["use_unknown"], mark, "{over}: {a}");
            assert_ne!(r["path_form"], json!("confirmed"), "{over}: {a}");
        }
        assert_eq!(a["text"].to_string().contains("use_unknown"), !sure, "{a}");
    }
}

/// The same one step further: the block gives the published project another
/// one of the build, and only that one uses the package.
#[test]
fn a_link_inside_a_build_that_a_filter_decides_is_marked() {
    for (over, sure) in [
        ("subprojects", true),
        ("subprojects.filter { it.name in listed }", false),
    ] {
        let dir = fixture_dir();
        let root = format!(
            "allprojects {{\n    group = \"x\"\n    version = \"1\"\n}}\nconfigure({over}) {{\n    dependencies {{ add(\"api\", project(\":b\")) }}\n}}\n"
        );
        let app = [
            (
                "settings.gradle.kts",
                "rootProject.name = \"r\"\ninclude(\"a\", \"b\")\n",
            ),
            ("build.gradle.kts", root.as_str()),
            (
                "a/build.gradle.kts",
                "plugins { `java-library`; `maven-publish` }\n",
            ),
            (
                "b/build.gradle.kts",
                "plugins { `java-library`; `maven-publish` }\ndependencies { api(\"g:v:1\") }\n",
            ),
        ];
        let v = [
            ("settings.gradle.kts", "rootProject.name = \"v\"\n"),
            (
                "build.gradle.kts",
                "plugins { `java-library`; `maven-publish` }\ngroup = \"g\"\nversion = \"1\"\n",
            ),
        ];
        let top = [
            ("settings.gradle.kts", "rootProject.name = \"top\"\n"),
            (
                "build.gradle.kts",
                "plugins { `java-library` }\ndependencies { api(\"x:a:1\") }\n",
            ),
        ];
        let f = build(
            &dir,
            vec![
                repo(&dir, "x/app", &app),
                repo(&dir, "x/top", &top),
                repo(&dir, "x/v", &v),
            ],
        );
        let core = core_on(&f, &f.graph, &["x/app", "x/top", "x/v"], Arm::Deps);
        let a = ask(&core, "lf_deps_impact", json!({"repo": "x/v"}));
        let rows = a["ok"]["results"]["results"].as_array().unwrap();
        let top = rows.iter().find(|r| r["repo"] == json!("x/top")).unwrap();
        assert_eq!(top["path"][1]["link"], json!("internal"), "{a}");
        let mark = if sure { Value::Null } else { json!(true) };
        assert_eq!(top["use_unknown"], mark, "{over}: {a}");
        let app = rows.iter().find(|r| r["repo"] == json!("x/app")).unwrap();
        assert_eq!(app["use_unknown"], Value::Null, "{over}: {a}");
    }
}

/// A module can have a package for certain in one scope and only maybe in
/// another: `b` declares it for its tests, and an unread filter may add it as
/// `implementation`. Every tool says so of the scope, and not of the module.
#[test]
fn what_an_unread_filter_decides_is_said_of_each_scope() {
    use lanternfish_deps::Scope;
    use lanternfish_deps::query::{self, Filters, Visible, parse_coordinate};
    const B: &str = "plugins { `java-library`; `maven-publish` }\ndependencies { testImplementation(\"g:n:1\") }\n";
    let settings = "rootProject.name = \"r\"\ninclude(\"a\", \"b\")\n";
    let run = |version: &str| {
        let dir = fixture_dir();
        let root = format!(
            "allprojects {{\n    group = \"x\"\n    version = \"1\"\n}}\nconfigure(subprojects.filter {{ it.name in listed }}) {{\n    dependencies {{ add(\"implementation\", \"g:n:{version}\") }}\n}}\n"
        );
        let app = [
            ("settings.gradle.kts", settings),
            ("build.gradle.kts", root.as_str()),
            ("b/build.gradle.kts", B),
        ];
        let n = [
            ("settings.gradle.kts", "rootProject.name = \"n\"\n"),
            (
                "build.gradle.kts",
                "plugins { `java-library`; `maven-publish` }\ngroup = \"g\"\nversion = \"1\"\n",
            ),
        ];
        let repos = vec![repo(&dir, "x/app", &app), repo(&dir, "x/n", &n)];
        let f = build(&dir, repos);
        let core = core_on(&f, &f.graph, &["x/app", "x/n"], Arm::Deps);
        (dir, f, core)
    };
    let (_dir, f, core) = run("1");
    let list = |tool: &str, args: Value| -> (Value, String) {
        let a = ask(&core, tool, args);
        (a["ok"]["results"].clone(), a["text"].to_string())
    };

    // By scope: both, those that have it for certain, and those that may.
    let c = json!({"coordinate": "maven:g:n"});
    for (tool, args) in [
        ("lf_deps_dependents", c.clone()),
        ("lf_deps_dependencies", json!({"repo": "x/app"})),
    ] {
        let (r, text) = list(tool, args);
        let rows = r["results"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{r}");
        assert_eq!(rows[0]["scopes"], json!(["compile", "test"]), "{r}");
        assert_eq!(rows[0]["use_unknown_scopes"], json!(["compile"]), "{r}");
        assert_eq!(rows[0]["use_unknown"], Value::Null, "{r}");
        assert_eq!(rows[0]["declared"][0]["scope"], json!("test"), "{r}");
        assert_eq!(rows[0]["declared"][0]["use_unknown"], Value::Null, "{r}");
        assert_eq!(rows[0]["declared"][1]["use_unknown"], json!(true), "{r}");
        assert_eq!(r["total_use_unknown"], Value::Null, "{r}");
        assert!(text.contains("use_unknown(compile)"), "{text}");
    }

    // Of the scope alone that is asked for, the row is not a use.
    let conn = rusqlite::Connection::open(&f.graph).unwrap();
    let asked = |scope: Scope| Filters {
        scopes: vec![scope],
        ..Filters::default()
    };
    let n = parse_coordinate("maven:g:n").unwrap();
    for (scope, open) in [(Scope::Compile, 1), (Scope::Test, 0)] {
        let f = asked(scope);
        let r = query::dependents(&conn, &n, None, &f, &Visible::All).unwrap();
        assert_eq!(r.results[0].use_unknown, open == 1, "{r:?}");
        assert_eq!((r.total, r.total_use_unknown), (1, open), "{r:?}");
        assert_eq!((r.total_repos, r.total_repos_use_unknown), (1, open));
        let r = query::dependencies(&conn, "x/app", &f, &Visible::All).unwrap();
        assert_eq!(r.results[0].use_unknown, open == 1, "{r:?}");
        assert_eq!((r.total, r.total_use_unknown), (1, open), "{r:?}");
    }

    // A walk along the scope that is not certain, and one along both.
    let (r, text) = list("lf_deps_impact", json!({"repo": "x/n"}));
    assert_eq!(r["results"][0]["use_unknown"], json!(true), "{r}");
    assert_eq!(r["total_use_unknown"], json!(1), "{r}");
    assert_eq!(r["results"][0]["edges_use_unknown"], json!(1), "{r}");
    assert!(text.contains("1 dependents (1 use_unknown)"), "{text}");
    assert!(text.contains("(1 coordinates, 1 use_unknown)"), "{text}");
    let both = json!({"repo": "x/n", "include_test": true});
    let (r, text) = list("lf_deps_impact", both);
    let hop = &r["results"][0]["path"][0];
    assert_eq!(hop["scope"], json!("test"), "{r}");
    assert_eq!(hop["use_unknown"], Value::Null, "{r}");
    assert_eq!(hop["use_unknown_scopes"], json!(["compile"]), "{r}");
    assert_eq!(r["total_use_unknown"], Value::Null, "{r}");
    assert_eq!(r["results"][0]["edges_use_unknown"], Value::Null, "{r}");
    assert!(text.contains("use_unknown(compile)"), "{text}");
    // Neither scope is followed.
    let f = Filters::default();
    let r = query::impact(&conn, "x/n", &[Scope::Runtime], 3, &f, &Visible::All).unwrap();
    let left = &r.excluded_by_scope[0];
    assert_eq!(left.scopes, ["compile", "test"], "{r:?}");
    assert_eq!(left.use_unknown_scopes, ["compile"], "{r:?}");

    // The versions: a row for each scope.
    let (r, text) = list("lf_deps_resolved_versions", c.clone());
    let rows = r["results"].as_array().unwrap();
    let of = |scope: &str| rows.iter().find(|x| x["scope"] == json!(scope)).unwrap();
    assert_eq!(rows.len(), 2, "{r}");
    assert_eq!(
        of("compile")["build"]["notes"],
        json!(["use_unknown"]),
        "{r}"
    );
    assert_eq!(of("test")["build"]["notes"], Value::Null, "{r}");
    assert_eq!(r["total_use_unknown"], json!(1), "{r}");
    assert_eq!(r["total_repos_use_unknown"], Value::Null, "{r}");
    assert!(text.contains("1 rows use_unknown"), "{text}");

    // The claims.
    let verdict = |core: &_, kind: &str, subject: Value| {
        let args = json!({"claims": [{"repo": "x/app", "kind": kind, "subject": subject}]});
        let a = ask(core, "verify_claims", args);
        a["ok"]["results"][0].clone()
    };
    for via in ["direct", "any"] {
        for (scope, want) in [
            ("runtime", "unverifiable"),
            ("dev", "supported"),
            ("all", "supported"),
        ] {
            let subject = json!({"coordinate": "maven:g:n", "via": via, "scope": scope});
            let got = verdict(&core, "depends_on", subject);
            assert_eq!(got["verdict"], json!(want), "{via} {scope}: {got}");
            let said = got.to_string().contains("has it needs evaluation");
            assert_eq!(said, want == "unverifiable", "{via} {scope}: {got}");
            assert!(!got["reason"].to_string().contains("compile"), "{got}");
        }
    }

    // Another version than the certain one: nothing is outside of a range.
    let (_dir, _f, core) = run("5");
    for range in ["[5,6)", "[0,1)"] {
        let subject =
            json!({"coordinate": format!("maven:g:n@{range}"), "via": "direct", "scope": "all"});
        let got = verdict(&core, "depends_on", subject);
        assert_eq!(got["verdict"], json!("unverifiable"), "{range}: {got}");
        let args = json!({"coordinate": "maven:g:n", "version_range": range});
        let a = ask(&core, "lf_deps_dependents", args);
        let rows = a["ok"]["results"]["results"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{range}: {a}");
        assert_eq!(rows[0]["version_unknown"], json!(true), "{range}: {a}");
    }
}

/// How many repositories use a package: those that only may use it are told.
#[test]
fn the_counts_of_dependents_say_which_only_may_be_one() {
    let dir = fixture_dir();
    let lib = "plugins { `java-library`; `maven-publish` }\ngroup = \"g\"\nversion = \"1\"\n";
    let uses = "plugins { `java-library` }\ndependencies { api(\"g:n:1\") }\n";
    let may = "configure(x) { dependencies { add(\"api\", \"g:n:1\") } }\n";
    let both = format!("{uses}{may}");
    let one = |body: &'static str| [("build.gradle.kts", body)];
    let n = [
        ("settings.gradle.kts", "rootProject.name = \"n\"\n"),
        ("build.gradle.kts", lib),
    ];
    let both = [("build.gradle.kts", both.as_str())];
    let repos = vec![
        repo(&dir, "x/n", &n),
        repo(&dir, "x/may", &one(may)),
        repo(&dir, "x/uses", &one(uses)),
        repo(&dir, "x/both", &both),
    ];
    let f = build(&dir, repos);
    let all = ["x/n", "x/may", "x/uses", "x/both"];
    let count = |seen: &[&str]| {
        let core = core_on(&f, &f.graph, seen, Arm::Deps);
        let a = ask(&core, "lf_deps_publishes", json!({"repo": "x/n"}));
        let b = ask(&core, "lf_deps_resolve", json!({"coordinate": "maven:g:n"}));
        let p = &a["ok"]["results"]["results"][0];
        let r = &b["ok"]["results"];
        for k in ["dependent_repos", "dependent_repos_use_unknown"] {
            assert_eq!(p[k], r[k], "{a} {b}");
        }
        let text = format!("{}{}", a["text"], b["text"]);
        assert_eq!(
            text.matches("(1 use_unknown)").count(),
            if p["dependent_repos_use_unknown"].is_null() {
                0
            } else {
                2
            },
            "{text}"
        );
        (
            p["dependent_repos"].clone(),
            p["dependent_repos_use_unknown"].clone(),
        )
    };
    assert_eq!(count(&all), (json!(3), json!(1)));
    // A row that is open in each of its scopes says no more than that.
    let core = core_on(&f, &f.graph, &all, Arm::Deps);
    let c = json!({"coordinate": "maven:g:n"});
    let a = ask(&core, "lf_deps_dependents", c.clone());
    let text = a["text"].to_string();
    assert!(text.contains(" use_unknown "), "{text}");
    assert!(!text.contains("use_unknown(compile)"), "{text}");
    assert_eq!(a["ok"]["results"]["total_repos"], json!(3), "{a}");
    assert_eq!(
        a["ok"]["results"]["total_repos_use_unknown"],
        json!(1),
        "{a}"
    );
    let a = ask(&core, "lf_deps_resolved_versions", c);
    assert_eq!(a["ok"]["results"]["total_repos"], json!(3), "{a}");
    assert_eq!(
        a["ok"]["results"]["total_repos_use_unknown"],
        json!(1),
        "{a}"
    );
    // One that the caller cannot see is in neither count.
    assert_eq!(count(&["x/n", "x/uses"]), (json!(1), Value::Null));
    assert_eq!(count(&["x/n", "x/may"]), (json!(1), json!(1)));
}

/// What is certain is told from the marks of another module, of another package
/// and of a block that comes first; and a version that is known for certain does
/// not hide the row that may add another one.
#[test]
fn a_mark_is_no_mark_of_what_stands_beside_it() {
    use lanternfish_deps::query::{self, Filters, Visible, parse_coordinate};
    let dir = fixture_dir();
    let lib = [
        ("settings.gradle.kts", "include(\"n\", \"m\")\n"),
        (
            "build.gradle.kts",
            "subprojects { group = \"g\"; version = \"1\"; apply(plugin = \"maven-publish\") }\n",
        ),
        ("n/build.gradle.kts", "\n"),
        ("m/build.gradle.kts", "\n"),
    ];
    let bom = [(
        "pom.xml",
        "<project><modelVersion>4.0.0</modelVersion><groupId>h</groupId><artifactId>bom</artifactId><version>1</version><packaging>pom</packaging><dependencyManagement><dependencies><dependency><groupId>g</groupId><artifactId>n</artifactId><version>5</version></dependency></dependencies></dependencyManagement></project>\n",
    )];
    // `b` for its tests, `a` only if a filter lets it through; and `b` with
    // another package in the same way.
    let two = [
        ("settings.gradle.kts", "include(\"a\", \"b\")\n"),
        (
            "build.gradle.kts",
            "configure(subprojects.filter { q && it.name != \"b\" }) { dependencies { add(\"api\", \"g:n:1\") } }\nconfigure(subprojects.filter { q && it.name != \"a\" }) { dependencies { add(\"runtimeOnly\", \"g:m:1\") } }\n",
        ),
        ("a/build.gradle.kts", "\n"),
        (
            "b/build.gradle.kts",
            "dependencies { testImplementation(\"g:n:1!!\") }\n",
        ),
    ];
    // The block that is open comes first.
    let first = [
        ("settings.gradle.kts", "include(\"c\")\n"),
        (
            "build.gradle.kts",
            "configure(subprojects.filter { q }) { dependencies { add(\"api\", \"g:n:5\") } }\nsubprojects { dependencies { add(\"testImplementation\", \"g:n:1\") } }\n",
        ),
        ("c/build.gradle.kts", "\n"),
    ];
    // Its own row and the open one are alike, and so are the open one and what
    // a platform manages.
    let alike = [
        ("settings.gradle.kts", "include(\"d\", \"e\", \"f\")\n"),
        (
            "build.gradle.kts",
            "configure(subprojects.filter { q }) { dependencies { add(\"api\", \"g:n:5\") } }\n",
        ),
        (
            "d/build.gradle.kts",
            "plugins { `java-library` }\ndependencies { api(\"g:n:5\") }\n",
        ),
        (
            "e/build.gradle.kts",
            "plugins { `java-library` }\ndependencies { api(enforcedPlatform(\"h:bom:1\")) }\n",
        ),
        (
            "f/build.gradle.kts",
            "plugins { `java-library` }\ndependencies { testImplementation(\"g:n:1!!\") }\n",
        ),
    ];
    let repos = vec![
        repo(&dir, "x/alike", &alike),
        repo(&dir, "x/bom", &bom),
        repo(&dir, "x/first", &first),
        repo(&dir, "x/lib", &lib),
        repo(&dir, "x/two", &two),
    ];
    let f = build(&dir, repos);
    let all = ["x/alike", "x/bom", "x/first", "x/lib", "x/two"];
    let core = core_on(&f, &f.graph, &all, Arm::Deps);

    let args = json!({"repo": "x/lib", "include_test": true});
    let a = ask(&core, "lf_deps_impact", args);
    let rows = a["ok"]["results"]["results"].as_array().unwrap();
    let two = rows.iter().find(|r| r["repo"] == json!("x/two")).unwrap();
    assert_eq!(two["path"][0]["scope"], json!("test"), "{a}");
    assert_eq!(two["path"][0]["use_unknown_scopes"], Value::Null, "{a}");
    assert_eq!(two["edges"], json!(2), "{a}");
    assert_eq!(two["edges_use_unknown"], json!(1), "{a}");

    let conn = rusqlite::Connection::open(&f.graph).unwrap();
    let n = parse_coordinate("maven:g:n").unwrap();
    let r = query::dependents(&conn, &n, None, &Filters::default(), &Visible::All).unwrap();
    let c = r.results.iter().find(|e| e.repo == "x/first").unwrap();
    let marks: Vec<bool> = c.declared.iter().map(|d| d.use_unknown).collect();
    assert_eq!(marks, [false, true], "{c:?}");

    // `1!!` is no other version, and `f` may still have 5.
    let r = query::dependents(&conn, &n, Some("[5,6)"), &Filters::default(), &Visible::All);
    let r = r.unwrap().results;
    let listed = |m: &str| r.iter().find(|e| e.module == m).map(|e| e.version_unknown);
    assert_eq!(listed("f/build.gradle.kts"), Some(true), "{r:?}");
    assert_eq!(listed("b/build.gradle.kts"), None, "{r:?}");

    let a = ask(
        &core,
        "lf_deps_resolved_versions",
        json!({"coordinate": "maven:g:n"}),
    );
    let rows = a["ok"]["results"]["results"].as_array().unwrap();
    let of = |m: &str| -> Vec<(String, String)> {
        let path = json!(format!("{m}/build.gradle.kts"));
        let mine = rows.iter().filter(|r| r["module"] == path);
        let said = |r: &Value| {
            if r["build"]["notes"].to_string().contains("use_unknown") {
                "?"
            } else {
                ""
            }
        };
        mine.map(|r| {
            (
                r["role"].as_str().unwrap().to_string(),
                format!("{}{}", r["scope"].as_str().unwrap(), said(r)),
            )
        })
        .collect()
    };
    let want = |all: &[(&str, &str)]| -> Vec<(String, String)> {
        all.iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    };
    assert_eq!(of("d"), want(&[("direct", "compile")]), "{a}");
    assert_eq!(of("e").len(), 2, "{a}");
    assert!(of("e").iter().any(|r| r.0 == "managed"), "{a}");
    assert_eq!(
        of("f"),
        want(&[("direct", "test"), ("graph", "compile?")]),
        "{a}"
    );
}

/// A claim is settled by what is certain, whatever stands in front of it: a
/// publication, or a use in the scope that is asked for.
#[test]
fn a_claim_is_settled_by_what_is_certain_beside_a_mark() {
    const PUB: &str = "apply(plugin = \"maven-publish\")\npublishing { publications { create<MavenPublication>(\"m\") } }\n";
    let dir = fixture_dir();
    let root = "allprojects { group = \"g\"; version = \"1\" }\nconfigure(subprojects.filter { q }) { apply(plugin = \"maven-publish\"); publishing { publications { create<MavenPublication>(\"m\") } } }\n";
    let twice = [
        ("settings.gradle.kts", "include(\"x:n\", \"y:n\")\n"),
        ("build.gradle.kts", root),
        ("x/n/build.gradle.kts", "\n"),
        ("y/n/build.gradle.kts", PUB),
    ];
    let n5 = "configure(subprojects.filter { q }) { dependencies { add(\"testImplementation\", \"g:n:5!!\") } }\n";
    let own = "plugins { `java-library` }\ndependencies { implementation(\"g:n:1!!\") }\n";
    let after = [
        ("settings.gradle.kts", "include(\"a\")\n"),
        ("build.gradle.kts", n5),
        ("a/build.gradle.kts", own),
    ];
    // The other way round, and the same version twice in one scope.
    let turned = [
        ("settings.gradle.kts", "include(\"a\")\n"),
        (
            "build.gradle.kts",
            "configure(subprojects.filter { q }) { dependencies { add(\"implementation\", \"g:n:1!!\") } }\n",
        ),
        ("a/build.gradle.kts", own),
    ];
    // A lower bound is another thing than that version alone.
    let loose = [
        ("settings.gradle.kts", "include(\"a\")\n"),
        (
            "build.gradle.kts",
            "configure(subprojects.filter { q }) { dependencies { add(\"implementation\", \"g:n:1\") } }\n",
        ),
        ("a/build.gradle.kts", own),
    ];
    let repos = vec![
        repo(&dir, "x/after", &after),
        repo(&dir, "x/loose", &loose),
        repo(&dir, "x/turned", &turned),
        repo(&dir, "x/twice", &twice),
    ];
    let f = build(&dir, repos);
    let all = ["x/after", "x/loose", "x/turned", "x/twice"];
    let core = core_on(&f, &f.graph, &all, Arm::Deps);
    let verdict = |at: &str, kind: &str, subject: Value| {
        let args = json!({"claims": [{"repo": at, "kind": kind, "subject": subject}]});
        ask(&core, "verify_claims", args)["ok"]["results"][0].clone()
    };
    let got = verdict("x/twice", "publishes", json!({"coordinate": "maven:g:n"}));
    assert_eq!(got["verdict"], json!("supported"), "{got}");
    assert!(got.to_string().contains("y/n/build.gradle.kts"), "{got}");

    let of = |scope: &str, range: &str| {
        let c = format!("maven:g:n@{range}");
        let subject = json!({"coordinate": c, "via": "direct", "scope": scope});
        verdict("x/after", "depends_on", subject)
    };
    for (scope, range, want) in [
        ("runtime", "[1,2)", "supported"),
        ("runtime", "[5,6)", "contradicted"),
        // The tests may have 5.
        ("all", "[5,6)", "unverifiable"),
        ("dev", "[5,6)", "unverifiable"),
    ] {
        let got = of(scope, range);
        assert_eq!(got["verdict"], json!(want), "{scope} {range}: {got}");
    }

    let args = json!({"coordinate": "maven:g:n"});
    let a = ask(&core, "lf_deps_resolved_versions", args);
    let rows = a["ok"]["results"]["results"].as_array().unwrap();
    let count = |repo: &str| rows.iter().filter(|r| r["repo"] == json!(repo)).count();
    assert_eq!(count("x/turned"), 1, "{a}");
    assert_eq!(count("x/loose"), 2, "{a}");
}

/// A project with the name of a test project that an unread filter lets
/// through: Gradle publishes it, so who uses it is still found. That it is
/// published is not certain.
#[test]
fn a_publication_that_a_filter_leaves_open_keeps_its_dependents() {
    for (over, sure) in [
        ("subprojects", true),
        ("subprojects.filter { it.name !in q }", false),
    ] {
        let dir = fixture_dir();
        let root = format!(
            "allprojects {{\n    group = \"g\"\n    version = \"1\"\n}}\nconfigure({over}) {{ apply(plugin = \"maven-publish\"); publishing {{ publications {{ create<MavenPublication>(\"m\") }} }} }}\n"
        );
        let kit = [
            ("settings.gradle.kts", "include(\"kit-tests\", \"b\")\n"),
            ("build.gradle.kts", root.as_str()),
            ("kit-tests/build.gradle.kts", "plugins { `java-library` }\n"),
            ("b/build.gradle.kts", "plugins { `java-library` }\n"),
        ];
        let app = [(
            "build.gradle.kts",
            "plugins { `java-library` }\ndependencies { api(\"g:kit-tests:1\") }\n",
        )];
        let repos = vec![repo(&dir, "x/app", &app), repo(&dir, "x/kit", &kit)];
        let f = build(&dir, repos);
        let core = core_on(&f, &f.graph, &["x/app", "x/kit"], Arm::Deps);
        let a = ask(&core, "lf_deps_impact", json!({"repo": "x/kit"}));
        assert_eq!(a["ok"]["results"]["total"], json!(1), "{over}: {a}");
        let c = "maven:g:kit-tests";
        let a = ask(&core, "lf_deps_resolve", json!({"coordinate": c}));
        assert_eq!(a["ok"]["results"]["status"], json!("in-corpus"), "{a}");
        let a = ask(&core, "lf_deps_publishes", json!({"repo": "x/kit"}));
        let rows = a["ok"]["results"]["results"].as_array().unwrap();
        let row = rows.iter().find(|r| r["coordinate"] == json!(c)).unwrap();
        let mark = if sure { Value::Null } else { json!(true) };
        assert_eq!(row["publish_unknown"], mark, "{over}: {a}");
        assert_eq!(
            a["text"].to_string().contains("publish_unknown"),
            !sure,
            "{a}"
        );
        let args = json!({"claims": [
            {"repo": "x/kit", "kind": "publishes", "subject": {"coordinate": c}}
        ]});
        let a = ask(&core, "verify_claims", args);
        let want = if sure { "supported" } else { "unverifiable" };
        assert_eq!(a["ok"]["results"][0]["verdict"], json!(want), "{over}: {a}");
    }
}
