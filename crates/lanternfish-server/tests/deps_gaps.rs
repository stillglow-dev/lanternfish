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

/// The files of one repository, as `(path, content)`.
type Texts<'t> = Vec<(&'t str, &'t str)>;

/// `f` as `rules` see it, and what they see built alone: the same calls give
/// the same bytes, but for the token of the snapshot.
fn assert_hidden_is_absent(f: &Built, alone: &Built, rules: &[&str], calls: &[(&str, Value)]) {
    let all = core_on(f, &f.graph, rules, Arm::Full);
    let few = core_on(alone, &alone.graph, rules, Arm::Full);
    for (tool, args) in calls {
        let [x, y] = [&all, &few].map(|core| {
            let a = ask(core, tool, args.clone());
            let token = a["ok"]["snapshot"].as_str().unwrap_or("<none>").to_string();
            a.to_string().replace(&token, "<snapshot>")
        });
        assert_eq!(x, y, "{tool} {args}");
    }
}

/// The verdict of the claim that every version of `c` in `repo`, or in its
/// `module`, is in `range`, and why.
fn in_range(core: &Core, repo: &str, c: &str, range: &str, more: Value) -> (String, String) {
    let mut subject = json!({"coordinate": c, "range": range});
    let given = more.as_object().unwrap().clone();
    subject.as_object_mut().unwrap().extend(given);
    let claim = json!({"kind": "resolved_version_in_range", "repo": repo, "subject": subject});
    let a = ask(core, "verify_claims", json!({"claims": [claim]}));
    let r = &a["ok"]["results"][0];
    let of = |k: &str| r[k].as_str().unwrap_or_else(|| panic!("{a}")).to_string();
    (of("verdict"), of("reason"))
}

/// uv takes a package from one of several places, by platform: each of them is
/// told, in whatever order they are listed, and none is taken for a registry.
#[test]
fn every_place_of_a_python_package_is_told() {
    const HERE: &str = "{ path = \"libs/left\", marker = \"sys_platform == 'win32'\" }";
    const GIT: &str =
        "{ git = \"https://h.invalid/x_left.git\", marker = \"sys_platform == 'linux'\" }";
    const OTHER: &str =
        "{ git = \"https://h.invalid/x_other.git\", marker = \"sys_platform == 'darwin'\" }";
    const INDEX: &str = "{ index = \"cpu\", marker = \"sys_platform == 'darwin'\" }";
    let dir = fixture_dir();
    let left = "[project]\nname = \"left\"\nversion = \"3.0\"\n";
    let app = |list: &[&str]| {
        format!(
            "[project]\nname = \"app\"\ndependencies = [\"left>=1\"]\n\n[tool.uv.sources]\nleft = [{}]\n",
            list.join(", ")
        )
    };
    let cases = [
        ("x/path-first", vec![HERE, GIT], vec!["x/left"]),
        ("x/git-first", vec![GIT, HERE], vec!["x/left"]),
        ("x/two", vec![HERE, OTHER, GIT], vec!["x/left", "x/other"]),
        ("x/path-index", vec![HERE, INDEX], vec![]),
        ("x/path-else", vec![HERE], vec![]),
    ];
    let texts: Vec<String> = cases.iter().map(|(_, l, _)| app(l)).collect();
    let make = |dir: &Path, others: bool| {
        let mut all: Vec<RepoEntry> = cases
            .iter()
            .zip(&texts)
            .map(|((id, ..), text)| {
                let files = [
                    ("pyproject.toml", text.as_str()),
                    ("libs/left/pyproject.toml", left),
                ];
                repo(dir, id, &files)
            })
            .collect();
        if others {
            all.push(repo(dir, "x/left", &[("pyproject.toml", left)]));
            all.push(repo(dir, "x/other", &[("pyproject.toml", left)]));
        }
        build(dir, all)
    };
    let f = make(&dir, true);
    for (id, list, from) in &cases {
        let core = core_on(&f, &f.graph, &[id, "x/left", "x/other"], Arm::Full);
        // Not one place alone says what is built.
        for range in [">=1", ">=2", "<1"] {
            for direct in [true, false] {
                let more = json!({"include_lock_only": !direct});
                let (verdict, why) = in_range(&core, id, "pypi:left", range, more);
                assert_eq!(verdict, "unverifiable", "{id} {range}: {why}");
            }
        }
        let args = json!({"coordinate": "pypi:left", "version_range": ">=9"});
        let a = ask(&core, "lf_deps_dependents", args);
        let rows = a["ok"]["results"]["results"].as_array().unwrap();
        let row = rows.iter().find(|r| r["repo"] == json!(id)).unwrap();
        assert_eq!(row["version_unknown"], json!(true), "{a}");
        let said = row["declared"].to_string();
        for (place, name) in [
            (HERE, "libs/left"),
            (GIT, "x_left.git"),
            (OTHER, "x_other.git"),
        ] {
            let want = list.contains(&place);
            assert_eq!(said.contains(name), want, "{id} {name}: {said}");
        }
        // The repository of a place is one that the project depends on, and a
        // project beside it does not hide it.
        for publisher in ["x/left", "x/other"] {
            let a = ask(&core, "lf_deps_impact", json!({"repo": publisher}));
            let found = a["ok"]["results"]["results"].to_string().contains(id);
            assert_eq!(found, from.contains(&publisher), "{id} {publisher}: {a}");
        }
        let a = ask(&core, "lf_deps_dependencies", json!({"repo": id}));
        let rows = a["ok"]["results"]["results"].as_array().unwrap();
        let kinds: Vec<_> = rows.iter().map(|r| &r["resolution"]["kind"]).collect();
        match from.is_empty() {
            true => assert_eq!(a["ok"]["results"]["hidden"]["internal"], json!(1), "{a}"),
            false => assert_eq!(kinds, [&json!("cross-repo")], "{id}: {a}"),
        }
    }
    // Who does not see the repositories reads what they would without them.
    let few = fixture_dir();
    let alone = make(&few, false);
    for (id, ..) in &cases {
        let claim = json!({"kind": "resolved_version_in_range", "repo": id, "subject": {"coordinate": "pypi:left", "range": ">=1"}});
        let mut calls = direct(id, "pypi:left").to_vec();
        calls.push(("lf_deps_impact", json!({"repo": id})));
        calls.push(("verify_claims", json!({"claims": [claim]})));
        assert_hidden_is_absent(&f, &alone, &[id], &calls);
    }
}

/// The root of a uv workspace can say where the packages of its members come
/// from. One that was not read is told of a question about a member.
#[test]
fn an_unread_workspace_root_is_told_for_a_member() {
    let dir = fixture_dir();
    let member = "[project]\nname = \"m\"\ndependencies = [\"left==1.0\"]\n";
    let root = "[project]\nname = \"root\"\n\n[tool.uv.workspace]\nmembers = [\"libs/*\"]\n";
    let big = format!("{root}# {}\n", "x".repeat(300 << 10));
    let broken = format!("{root}\n[tool.uv.sources\n");
    let read = "libs/a/uv.lock";
    let lock = "version = 1\n\n[[package]]\nname = \"left\"\nversion = \"1.0\"\nsource = { registry = \"https://pypi.org/simple\" }\n";
    let at = |path: &'static str, text| {
        vec![
            (path, text),
            ("libs/a/pyproject.toml", member),
            (read, lock),
        ]
    };
    let cases = [
        (
            "r/link",
            at("pyproject.toml", "link:config/pyproject.toml"),
            true,
        ),
        ("r/broken", at("pyproject.toml", &broken), true),
        ("r/big", at("pyproject.toml", &big), true),
        ("r/nested", at("libs/pyproject.toml", &broken), true),
        ("r/read", at("pyproject.toml", root), false),
        // Neither of these is above the module.
        ("r/beside", at("libs/b/pyproject.toml", &broken), false),
        ("r/below", at("libs/a/c/pyproject.toml", &broken), false),
        // This one is, and no workspace of uv is made by it.
        ("r/setup", at("setup.py", "\u{FFFD}("), false),
    ];
    let made = cases.iter().map(|(id, files, _)| repo(&dir, id, files));
    let f = build(&dir, made.collect());
    for (id, files, want) in &cases {
        let core = core_on(&f, &f.graph, &[id], Arm::Full);
        let at = format!("{id}@main:{}", files[0].0);
        for module in ["libs/a", "libs/a/", "libs/a/pyproject.toml"] {
            for indirect in [false, true] {
                let args = json!({"repo": id, "module": module, "include_lock_only": indirect});
                let a = ask(&core, "lf_deps_build_facts", args);
                let r = reasons(&a);
                let reason = match indirect {
                    true => "indirect_not_read",
                    false => "manifest_not_read",
                };
                let expect = if *want { vec![reason] } else { vec![] };
                assert_eq!(r, expect, "{id} {module}: {a}");
                if *want && !indirect {
                    assert!(hint(&a, reason).unwrap().contains(&at), "{a}");
                }
                let more = json!({"module": module, "include_lock_only": indirect});
                let (verdict, why) = in_range(&core, id, "pypi:left", "==1.0", more);
                let expect = if *want { "unverifiable" } else { "supported" };
                assert_eq!(verdict, expect, "{id} {module}: {why}");
            }
        }
    }
    // Only a Python project has such a root.
    let go = "module h.test/m\n\ngo 1.22\n\nrequire h.test/left v1.0.0\n";
    let files = [("pyproject.toml", broken.as_str()), ("libs/go/go.mod", go)];
    let dir = fixture_dir();
    let f = build(&dir, vec![repo(&dir, "r/go", &files)]);
    let core = core_on(&f, &f.graph, &["r/go"], Arm::Full);
    for indirect in [false, true] {
        let args =
            json!({"repo": "r/go", "module": "libs/go/go.mod", "include_lock_only": indirect});
        let a = ask(&core, "lf_deps_build_facts", args);
        assert!(reasons(&a).is_empty(), "{a}");
    }
}

/// What the build requirements of a Python project pull in is in no lockfile:
/// that is told with their names, apart from what a lockfile lacks, and only
/// where the question is about the build too.
#[test]
fn build_requirements_are_told_by_name() {
    const REASON: &str = "build_requirements_not_read";
    const BUILT: &str = "[build-system]\nrequires = [\"hatchling>=1\", \"hatch-vcs\"]\nbuild-backend = \"hatchling.build\"\n\n";
    const PROJECT: &str =
        "[project]\nname = \"app\"\nversion = \"1\"\ndependencies = [\"left>=1\"]\n";
    const EMPTY: &str = "[project]\nname = \"app\"\nversion = \"1\"\n";
    const DYNAMIC: &str = "[project]\nname = \"app\"\ndynamic = [\"dependencies\"]\n";
    let dir = fixture_dir();
    let entry = |name: &str| {
        format!(
            "[[package]]\nname = \"{name}\"\nversion = \"1.5\"\nsource = {{ registry = \"https://pypi.org/simple\" }}\n\n"
        )
    };
    let lock = |names: &[&str]| {
        let all: String = names.iter().map(|n| entry(n)).collect();
        format!("version = 1\n\n{all}")
    };
    let left = lock(&["left", "deep"]);
    let one = lock(&["left", "deep", "hatchling"]);
    let both = lock(&["left", "deep", "hatchling", "hatch-vcs"]);
    let (built, only) = (format!("{BUILT}{PROJECT}"), format!("{BUILT}{EMPTY}"));
    let dynamic = format!("{BUILT}{DYNAMIC}");
    let cases: [(&str, Texts<'_>, &[&str], bool); 9] = [
        (
            "b/locked",
            vec![("pyproject.toml", &built), ("uv.lock", &left)],
            &["hatch-vcs", "hatchling"],
            false,
        ),
        (
            "b/listed-one",
            vec![("pyproject.toml", &built), ("uv.lock", &one)],
            &["hatch-vcs"],
            false,
        ),
        (
            "b/listed",
            vec![("pyproject.toml", &built), ("uv.lock", &both)],
            &[],
            false,
        ),
        // One lockfile that lists them is enough.
        (
            "b/two-locks",
            vec![
                ("pyproject.toml", &built),
                ("poetry.lock", &both),
                ("uv.lock", &left),
            ],
            &[],
            false,
        ),
        (
            "b/none",
            vec![("pyproject.toml", PROJECT), ("uv.lock", &left)],
            &[],
            false,
        ),
        // There is nothing else that a lockfile could list.
        (
            "b/only",
            vec![("pyproject.toml", &only)],
            &["hatch-vcs", "hatchling"],
            false,
        ),
        // Something else is missing, and the entry on that says enough.
        ("b/no-lock", vec![("pyproject.toml", &built)], &[], true),
        ("b/dynamic", vec![("pyproject.toml", &dynamic)], &[], true),
        (
            "b/pdm",
            vec![("pyproject.toml", &only), ("pdm.lock", "[metadata]\n")],
            &[],
            true,
        ),
    ];
    let made = |dir: &Path, only: Option<&str>| {
        let all = cases
            .iter()
            .filter(|(id, ..)| only.is_none_or(|o| o == *id));
        build(
            dir,
            all.map(|(id, files, ..)| repo(dir, id, files)).collect(),
        )
    };
    let f = made(&dir, None);
    for (id, _, names, missing) in &cases {
        let core = core_on(&f, &f.graph, &[id], Arm::Full);
        let want = match (names.is_empty(), missing) {
            (_, true) => vec!["indirect_not_read"],
            (false, _) => vec![REASON],
            (true, _) => vec![],
        };
        let c = "pypi:deep";
        let asked = |scope: Option<&str>| {
            let mut all = vec![
                ("lf_deps_resolved_versions", json!({"coordinate": c})),
                (
                    "lf_deps_build_facts",
                    json!({"repo": id, "include_lock_only": true}),
                ),
            ];
            match scope {
                Some(s) => all.iter_mut().for_each(|(_, a)| a["scope"] = json!(s)),
                None => all.extend([
                    (
                        "lf_deps_dependents",
                        json!({"coordinate": c, "include_transitive": true}),
                    ),
                    (
                        "lf_deps_dependencies",
                        json!({"repo": id, "include_transitive": true}),
                    ),
                ]),
            }
            all
        };
        for scope in [None, Some("build"), Some("runtime"), Some("compile")] {
            for (tool, args) in asked(scope) {
                let a = ask(&core, tool, args);
                let build = matches!(scope, None | Some("build"));
                let want: Vec<&str> = want
                    .iter()
                    .copied()
                    .filter(|r| build || *r != REASON)
                    .collect();
                assert_eq!(reasons(&a), want, "{id} {tool} {scope:?}: {a}");
                if let Some(h) = hint(&a, REASON) {
                    let place = format!("{id}@main:pyproject.toml ({})", names.join(", "));
                    assert!(h.contains(&place), "{h}");
                    assert!(h.contains("is not in the files"), "{h}");
                    assert!(a["text"].as_str().unwrap().contains(REASON), "{a}");
                }
            }
        }
        // One about direct dependencies is not told.
        for (tool, args) in direct(id, c) {
            let a = ask(&core, tool, args);
            assert!(hint(&a, REASON).is_none(), "{id} {tool}: {a}");
        }
        // What a project needs to be built is not passed on to who uses it.
        if !missing {
            let subject = json!({"publication": "pypi:app", "dependency": "pypi:zebra"});
            let claim = json!({"kind": "exposes", "repo": id, "subject": subject});
            let a = ask(&core, "verify_claims", json!({"claims": [claim]}));
            let code = &a["ok"]["results"][0]["reason_code"];
            assert_eq!(code, &json!("not_exposed"), "{id}: {a}");
        }
        // A claim on every version of a package waits for them, one on what
        // the project uses when it runs does not.
        if !names.is_empty() && *id != "b/only" {
            let (verdict, why) = in_range(&core, id, "pypi:left", ">=1", json!({}));
            assert_eq!(verdict, "unverifiable", "{id}: {why}");
            assert!(why.contains("build requirements"), "{id}: {why}");
            let direct = json!({"include_lock_only": false});
            let (verdict, why) = in_range(&core, id, "pypi:left", ">=1", direct);
            assert_eq!(verdict, "supported", "{id}: {why}");
            for (scope, code) in [("runtime", "fact_outside"), ("all", "model_incomplete")] {
                let subject = json!({"coordinate": "pypi:left@>=2", "scope": scope});
                let claim = json!({"kind": "depends_on", "repo": id, "subject": subject});
                let a = ask(&core, "verify_claims", json!({"claims": [claim]}));
                assert_eq!(
                    a["ok"]["results"][0]["reason_code"],
                    json!(code),
                    "{scope}: {a}"
                );
            }
        }
    }
    // Who does not see a project is not told of it.
    let few = fixture_dir();
    let alone = made(&few, Some("b/none"));
    let calls = [
        (
            "lf_deps_dependents",
            json!({"coordinate": "pypi:deep", "include_transitive": true}),
        ),
        (
            "lf_deps_resolved_versions",
            json!({"coordinate": "pypi:deep"}),
        ),
        (
            "lf_deps_dependents",
            json!({"coordinate": "pypi:hatchling", "include_transitive": true}),
        ),
    ];
    assert_hidden_is_absent(&f, &alone, &["b/none"], &calls);
}

/// A `replace` gives an `// indirect` requirement another version, and so its
/// row, as it does for a direct one.
#[test]
fn a_replaced_indirect_requirement_is_told_in_its_row() {
    let dir = fixture_dir();
    let module = |replace: &str| {
        format!(
            "module h.test/app\n\ngo 1.22\n\nrequire h.test/direct v1.0.0\n\nrequire h.test/deep v1.0.0 // indirect\n\n{replace}\n"
        )
    };
    let fork = module(
        "replace (\n\th.test/deep => h.test/fork v1.4.0\n\th.test/direct => h.test/fork v1.4.0\n)",
    );
    let local = module("replace (\n\th.test/deep => ../deep\n\th.test/direct => ../deep\n)");
    let plain = module("");
    let make = |dir: &Path, ids: &[&str]| {
        let all = [("g/fork", &fork), ("g/local", &local), ("g/plain", &plain)];
        let all = all.iter().filter(|(id, _)| ids.contains(id));
        build(
            dir,
            all.map(|(id, text)| repo(dir, id, &[("go.mod", text)]))
                .collect(),
        )
    };
    let f = make(&dir, &["g/fork", "g/local", "g/plain"]);
    for name in ["go:h.test/deep", "go:h.test/direct"] {
        let of = |id: &str, range: Option<&str>| {
            let core = core_on(&f, &f.graph, &[id], Arm::Full);
            let mut args = json!({"coordinate": name, "include_transitive": true});
            if let Some(r) = range {
                args["version_range"] = json!(r);
            }
            let a = ask(&core, "lf_deps_dependents", args);
            assert_eq!(a["ok"]["complete"], json!(true), "{a}");
            let row = a["ok"]["results"]["results"][0].clone();
            let args = json!({"repo": id, "include_transitive": true});
            let a = ask(&core, "lf_deps_dependencies", args);
            let all = a["ok"]["results"]["results"].as_array().unwrap();
            let same = all.iter().find(|r| r["coordinate"] == json!(name)).unwrap();
            if range.is_none() {
                assert_eq!(same["resolved"], row["resolved"], "{a}");
            }
            row
        };
        let row = of("g/fork", None);
        assert_eq!(
            row["resolved"]["value"],
            json!("h.test/fork@v1.4.0"),
            "{row}"
        );
        assert_eq!(row["resolved"]["source"], json!("replace"), "{row}");
        let row = of("g/local", None);
        assert_eq!(row["resolved"]["kind"], json!("unresolved"), "{row}");
        assert_eq!(
            row["resolved"]["reason"],
            json!("local_replace ../deep"),
            "{row}"
        );
        // What it was before says nothing of what is built.
        for id in ["g/fork", "g/local"] {
            for range in ["v1.0.0", "v2.0.0"] {
                assert_eq!(
                    of(id, Some(range))["version_unknown"],
                    json!(true),
                    "{id} {range}"
                );
            }
        }
        let row = of("g/plain", Some("v1.0.0"));
        assert_ne!(row["version_unknown"], json!(true), "{row}");
    }
    let alone = make(&fixture_dir(), &["g/plain"]);
    let calls = [(
        "lf_deps_dependents",
        json!({"coordinate": "go:h.test/deep", "include_transitive": true}),
    )];
    assert_hidden_is_absent(&f, &alone, &["g/plain"], &calls);
}

/// A lockfile lists a package that another one brings from a folder: it has a
/// row, in the snapshot or not. One that is only a member of the workspace and
/// that nothing uses has none.
#[test]
fn an_indirect_package_from_a_folder_has_a_row() {
    let dir = fixture_dir();
    let py = |name: &str, deps: &str| {
        format!("[project]\nname = \"{name}\"\nversion = \"0.1.0\"\ndependencies = [{deps}]\n")
    };
    let app = format!(
        "{}\n[tool.uv.sources]\nnear = {{ path = \"../near\" }}\n",
        py("app", "\"near\"")
    );
    let near = format!(
        "{}\n[tool.uv.sources]\ndeep = {{ path = \"../deep\" }}\n",
        py("near", "\"deep\"")
    );
    let deep = py("deep", "");
    let uv = r#"version = 1

[manifest]
members = ["app", "idle"]

[[package]]
name = "app"
version = "0.1.0"
source = { virtual = "." }
dependencies = [{ name = "near" }]

[[package]]
name = "deep"
version = "0.1.0"
source = { directory = "../deep" }

[[package]]
name = "idle"
version = "0.1.0"
source = { editable = "idle" }
dependencies = [{ name = "idle", extra = ["x"] }]

[[package]]
name = "near"
version = "0.1.0"
source = { directory = "../near" }
dependencies = [{ name = "deep" }]
"#;
    let poetry_app = "[tool.poetry]\nname = \"app\"\nversion = \"0.1.0\"\n\n[tool.poetry.dependencies]\nnear = { path = \"../near\" }\n";
    let poetry = r#"[[package]]
name = "deep"
version = "0.1.0"

[package.source]
type = "directory"
url = "../deep"

[[package]]
name = "near"
version = "0.1.0"

[package.dependencies]
deep = "*"

[package.source]
type = "directory"
url = "../near"

[metadata]
lock-version = "2.1"
"#;
    let csproj = |refs: &str| {
        format!(
            "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup><ItemGroup>{refs}</ItemGroup></Project>"
        )
    };
    let to = |n: &str| {
        csproj(&format!(
            "<ProjectReference Include=\"..\\{n}\\{n}.csproj\" />"
        ))
    };
    let (net_app, net_near, net_deep) = (to("Near"), to("Deep"), csproj(""));
    let net = r#"{"version": 1, "dependencies": {"net8.0": {
  "deep": {"type": "Project"},
  "near": {"type": "Project", "dependencies": {"Deep": "[1.0.0, )"}}
}}}"#;
    let all: [(&str, Texts<'_>, &str); 5] = [
        (
            "l/uv",
            vec![
                ("app/pyproject.toml", &app),
                ("app/uv.lock", uv),
                ("near/pyproject.toml", &near),
                ("deep/pyproject.toml", &deep),
                ("app/idle/pyproject.toml", "[project]\nname = \"idle\"\n"),
            ],
            "app/pyproject.toml",
        ),
        // The folder is not in this repository.
        (
            "l/uv-gone",
            vec![("app/pyproject.toml", &app), ("app/uv.lock", uv)],
            "app/pyproject.toml",
        ),
        (
            "l/poetry",
            vec![
                ("app/pyproject.toml", poetry_app),
                ("app/poetry.lock", poetry),
                ("near/pyproject.toml", &near),
                ("deep/pyproject.toml", &deep),
            ],
            "app/pyproject.toml",
        ),
        (
            "l/net",
            vec![
                ("App/App.csproj", &net_app),
                ("App/packages.lock.json", net),
                ("Near/Near.csproj", &net_near),
                ("Deep/Deep.csproj", &net_deep),
            ],
            "App/App.csproj",
        ),
        (
            "l/net-gone",
            vec![
                ("App/App.csproj", &net_app),
                ("App/packages.lock.json", net),
            ],
            "App/App.csproj",
        ),
    ];
    let f = build(
        &dir,
        all.iter()
            .map(|(id, files, _)| repo(&dir, id, files))
            .collect(),
    );
    for (id, _, module) in &all {
        let eco = if id.contains("net") { "nuget" } else { "pypi" };
        let core = core_on(&f, &f.graph, &[id], Arm::Full);
        let rows = |name: &str, transitive: bool| -> Vec<Value> {
            let c = format!("{eco}:{name}");
            let args = json!({"coordinate": c, "include_transitive": transitive});
            let a = ask(&core, "lf_deps_dependents", args);
            let rows = a["ok"]["results"]["results"].as_array().unwrap();
            rows.iter()
                .filter(|r| r["module"] == json!(module))
                .cloned()
                .collect()
        };
        let deep = rows("deep", true);
        assert_eq!(deep.len(), 1, "{id}: {deep:?}");
        assert_eq!(deep[0]["transitive"], json!(true), "{id}: {deep:?}");
        let here = !id.ends_with("-gone");
        let kind = deep[0]["resolution"]["kind"].as_str().unwrap();
        assert_eq!(kind == "internal-resolved", here, "{id}: {deep:?}");
        assert_eq!(kind == "unresolved", !here, "{id}: {deep:?}");
        assert!(rows("deep", false).is_empty(), "{id}");
        let near = rows("near", false);
        assert_eq!(near.len(), 1, "{id}: {near:?}");
        // The lockfile adds nothing to what the project file says of it.
        let lock = near[0].to_string().contains("packages.lock.json");
        assert!(!lock, "{id}: {near:?}");
        assert!(rows("idle", true).is_empty(), "{id}");
        // Its version is not that of the package a registry has.
        for range in ["0.1.0", "9.0.0"] {
            let range = match eco {
                "pypi" => format!("=={range}"),
                _ => format!("[{range}]"),
            };
            let c = format!("{eco}:deep");
            let more = json!({"module": module});
            let (verdict, why) = in_range(&core, id, &c, &range, more);
            assert_eq!(verdict, "unverifiable", "{id} {range}: {why}");
        }
    }
    // The lockfile can give a project the name of its file or of its package;
    // it is one project, and none is its own dependency. Of two projects with
    // one name it is not known which it is.
    let named = |id: &str| {
        let id = format!("<PropertyGroup><PackageId>{id}</PackageId></PropertyGroup>");
        csproj("").replace("<ItemGroup>", &format!("{id}<ItemGroup>"))
    };
    let (acme, twin) = (named("Acme.Near"), named("Deep"));
    let net = net.replace(
        "\"net8.0\": {",
        "\"net8.0\": {\"app\": {\"type\": \"Project\"},",
    );
    let files = [
        ("App/App.csproj", net_app.as_str()),
        ("App/packages.lock.json", &net),
        ("Near/Near.csproj", &acme),
        ("Deep/Deep.csproj", &net_deep),
        ("Other/Other.csproj", &twin),
    ];
    let dir = fixture_dir();
    let two = build(&dir, vec![repo(&dir, "l/named", &files)]);
    let core = core_on(&two, &two.graph, &["l/named"], Arm::Full);
    for (name, want) in [
        ("acme.near", Some("internal-resolved")),
        ("near", None),
        ("app", None),
        ("deep", Some("unresolved")),
    ] {
        let args = json!({"coordinate": format!("nuget:{name}"), "include_transitive": true});
        let a = ask(&core, "lf_deps_dependents", args);
        let lock = a["ok"]["results"]
            .to_string()
            .contains("packages.lock.json");
        assert_eq!(lock, name == "deep", "{name}: {a}");
        let rows = a["ok"]["results"]["results"].as_array().unwrap();
        let kinds: Vec<_> = rows
            .iter()
            .map(|r| r["resolution"]["kind"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, Vec::from_iter(want), "{name}: {a}");
    }
    // NuGet's lockfile gives a project no version, and that is said.
    let core = core_on(&f, &f.graph, &["l/net"], Arm::Full);
    let args = json!({"coordinate": "nuget:deep"});
    let a = ask(&core, "lf_deps_resolved_versions", args);
    let rows = a["ok"]["results"]["unresolved"].to_string();
    assert!(rows.contains("lock_without_version"), "{a}");
    // `Near` has no lockfile of its own.
    let want = ["indirect_not_read", "unresolved_version"];
    assert_eq!(reasons(&a), want, "{a}");
    // Every package of the lockfile is known, also the one that is elsewhere.
    let core = core_on(&f, &f.graph, &["l/uv-gone"], Arm::Full);
    let args = json!({"coordinate": "pypi:deep", "include_transitive": true});
    let a = ask(&core, "lf_deps_dependents", args);
    assert_eq!(a["ok"]["complete"], json!(true), "{a}");
}

/// A lockfile has a package twice, from a folder on one platform and from a
/// registry on the others: the version of the registry is not all that is
/// built.
#[test]
fn a_locked_fork_from_a_folder_is_not_left_out() {
    let dir = fixture_dir();
    let py = |marker: &str| {
        format!(
            "[project]\nname = \"app\"\ndependencies = [\"left>=1\"]\n\n[tool.uv.sources]\nleft = [{{ path = \"../left\"{marker} }}]\n"
        )
    };
    let some = py(", marker = \"sys_platform == 'win32'\"");
    let entry = |version: &str, source: &str| {
        format!(
            "[[package]]\nname = \"left\"\nversion = \"{version}\"\nsource = {{ {source} }}\n\n"
        )
    };
    let index = entry("1.17.0", "registry = \"https://pypi.org/simple\"");
    let folder = entry("3.0.0", "directory = \"../left\"");
    let lock = format!("version = 1\n\n{index}{folder}");
    let left = "[project]\nname = \"left\"\nversion = \"3.0.0\"\n";
    let files = [
        ("app/pyproject.toml", some.as_str()),
        ("app/uv.lock", &lock),
        ("left/pyproject.toml", left),
    ];
    let gone = &files[..2];
    let made = vec![repo(&dir, "k/here", &files), repo(&dir, "k/gone", gone)];
    let f = build(&dir, made);
    for id in ["k/here", "k/gone"] {
        let core = core_on(&f, &f.graph, &[id], Arm::Full);
        for range in ["==1.17.0", ">=1", ">=2"] {
            for more in [json!({}), json!({"include_lock_only": false})] {
                let (verdict, why) = in_range(&core, id, "pypi:left", range, more);
                assert_eq!(verdict, "unverifiable", "{id} {range}: {why}");
            }
        }
        let a = ask(
            &core,
            "lf_deps_dependents",
            json!({"coordinate": "pypi:left"}),
        );
        let locked = a["ok"]["results"]["results"][0]["locked"].to_string();
        assert!(locked.contains("\"1.17.0\""), "{id}: {a}");
        assert!(locked.contains("\"3.0.0 @ ../left\""), "{id}: {a}");
    }
}

/// Where uv takes a package from git on some platforms only, the others have
/// that of the registry: the repository that publishes it has a dependent too.
#[test]
fn a_registry_beside_a_git_source_is_a_source_too() {
    let dir = fixture_dir();
    let app = "[project]\nname = \"app\"\ndependencies = [\"left>=1\"]\n\n[tool.uv.sources]\nleft = { git = \"https://h.invalid/y_fork.git\", marker = \"sys_platform == 'win32'\" }\n";
    let all = app.replace(", marker = \"sys_platform == 'win32'\"", "");
    let left = "[project]\nname = \"left\"\nversion = \"3.0\"\n";
    let made = [
        ("y/some", app),
        ("y/all", &all),
        ("y/left", left),
        ("y/fork", "[project]\nname = \"fork\"\n"),
    ];
    let made = made.map(|(id, text)| repo(&dir, id, &[("pyproject.toml", text)]));
    let f = build(&dir, made.to_vec());
    let seen = ["y/some", "y/all", "y/left", "y/fork"];
    let core = core_on(&f, &f.graph, &seen, Arm::Full);
    for (publisher, want) in [
        ("y/left", vec!["y/some"]),
        ("y/fork", vec!["y/all", "y/some"]),
    ] {
        let a = ask(&core, "lf_deps_impact", json!({"repo": publisher}));
        let rows = a["ok"]["results"]["results"].as_array().unwrap();
        let mut found: Vec<_> = rows.iter().map(|r| r["repo"].as_str().unwrap()).collect();
        found.sort_unstable();
        assert_eq!(found, want, "{publisher}: {a}");
    }
}

/// The verdict of a claim that `repo` depends on `c` (with a range) in
/// `scope`, and its code.
fn depends(core: &Core, repo: &str, c: &str, scope: &str) -> (String, String) {
    let subject = json!({"coordinate": c, "scope": scope});
    let claim = json!({"kind": "depends_on", "repo": repo, "subject": subject});
    let a = ask(core, "verify_claims", json!({"claims": [claim]}));
    let r = &a["ok"]["results"][0];
    let of = |k: &str| r[k].as_str().unwrap_or_else(|| panic!("{a}")).to_string();
    (of("verdict"), of("reason_code"))
}

/// The `declared` or `locked` values of the first dependent of `c`.
fn told(core: &Core, c: &str, list: &str) -> Vec<String> {
    let a = ask(core, "lf_deps_dependents", json!({"coordinate": c}));
    let facts = a["ok"]["results"]["results"][0][list].as_array();
    let facts = facts.unwrap_or_else(|| panic!("{a}")).iter();
    let mut all: Vec<_> = facts
        .map(|f| f["value"].as_str().unwrap().to_string())
        .collect();
    all.sort_unstable();
    all
}

/// Two requirements for one package on one line are two, also where uv takes
/// it from a place that is the same for both.
#[test]
fn two_bounds_on_one_line_are_both_told() {
    let dir = fixture_dir();
    let app = |sources: &str| {
        format!(
            "[project]\nname = \"app\"\ndependencies = [\"left>=1; python_version < '3.10'\", \"left>=2; python_version >= '3.10'\"]\n\n[tool.uv.sources]\nleft = {sources}\n"
        )
    };
    let git = "{ git = \"https://h.invalid/z_left.git\" }";
    let path = "{ path = \"libs/left\" }";
    let some = git.replace(" }", ", marker = \"sys_platform == 'linux'\" }");
    let here = path.replace(" }", ", marker = \"sys_platform == 'win32'\" }");
    let both = format!("[{some}, {here}]");
    let place = "git+https://h.invalid/z_left.git";
    let cases = [
        ("z/git", app(git), vec![place]),
        ("z/marker", app(&some), vec![place, ""]),
        ("z/both", app(&both), vec![place, "libs/left", ""]),
    ];
    let left = "[project]\nname = \"left\"\nversion = \"3.0\"\n";
    let made = cases.iter().map(|(id, text, _)| {
        let files = [
            ("pyproject.toml", text.as_str()),
            ("libs/left/pyproject.toml", left),
        ];
        repo(&dir, id, &files)
    });
    let f = build(&dir, made.collect());
    for (id, _, places) in &cases {
        let core = core_on(&f, &f.graph, &[id], Arm::Full);
        // One for each bound and place, each with every place of the bound.
        let mut want = Vec::new();
        for bound in [">=1", ">=2"] {
            let all: Vec<_> = places
                .iter()
                .map(|p| match p.is_empty() {
                    true => bound.to_string(),
                    false => format!("{bound} @ {p}"),
                })
                .collect();
            want.extend(vec![all.join(" || "); places.len()]);
        }
        want.sort_unstable();
        assert_eq!(told(&core, "pypi:left", "declared"), want, "{id}");
    }
}

/// A lockfile that has a build requirement without the extra that is asked for
/// does not have what the extra pulls in.
#[test]
fn an_extra_of_a_build_requirement_that_is_not_locked_is_told() {
    const REASON: &str = "build_requirements_not_read";
    let dir = fixture_dir();
    let entry = |name: &str, more: &str| {
        format!(
            "[[package]]\nname = \"{name}\"\nversion = \"0.29\"\nsource = {{ registry = \"https://pypi.org/simple\" }}\n{more}\n"
        )
    };
    let app = |dev: &str| {
        format!(
            "[build-system]\nrequires = [\"Versioneer[TOML]\"]\n\n[project]\nname = \"app\"\nversion = \"1\"\n\n[dependency-groups]\ndev = [\"{dev}\"]\n"
        )
    };
    // As uv 0.14 and Poetry 2.5 write them.
    let uv = |metadata: &str, entries: &str| {
        format!(
            "version = 1\n\n[[package]]\nname = \"app\"\nversion = \"1\"\nsource = {{ editable = \".\" }}\n\n[package.dev-dependencies]\ndev = [{{ name = \"versioneer\" }}]\n\n[package.metadata.requires-dev]\ndev = [{{ name = \"versioneer\"{metadata} }}]\n\n{entries}"
        )
    };
    let poetry = |entries: &str| format!("{entries}\n[metadata]\nlock-version = \"2.1\"\n");
    let tomli = entry("tomli", "");
    let bare = entry("versioneer", "");
    let with = entry(
        "versioneer",
        "\n[package.optional-dependencies]\ntoml = [{ name = \"tomli\" }]\n",
    );
    let extras = entry(
        "versioneer",
        "\n[package.extras]\ntoml = [\"tomli ; python_version < \\\"3.11\\\"\"]\n",
    );
    let nested = entry(
        "versioneer",
        "\n[package.extras]\ntoml = [\"tomli[more] (>=1)\"]\n",
    );
    let other = entry(
        "versioneer",
        "\n[package.extras]\nrich = [\"rich (>=13)\"]\n",
    );
    let (plain, extra) = (app("versioneer"), app("versioneer[toml]"));
    let some = ", extras = [\"toml\"], marker = \"python_version < '3'\"";
    let told = &["versioneer[toml]"][..];
    let cases: [(&str, &str, &str, String, &[&str]); 9] = [
        ("e/uv-bare", &plain, "uv.lock", uv("", &bare), told),
        // A package that is there for another reason does not settle it.
        (
            "e/uv-beside",
            &plain,
            "uv.lock",
            uv("", &format!("{bare}{tomli}")),
            told,
        ),
        (
            "e/uv-extra",
            &extra,
            "uv.lock",
            uv(", extras = [\"toml\"]", &format!("{with}{tomli}")),
            &[],
        ),
        // It is asked for, and pulls in nothing for these versions of Python.
        (
            "e/uv-empty",
            &extra,
            "uv.lock",
            uv(", extras = [\"toml\"]", &bare),
            &[],
        ),
        // It is asked for where no version of Python may have it.
        ("e/uv-some", &plain, "uv.lock", uv(some, &bare), told),
        (
            "e/poetry-bare",
            &plain,
            "poetry.lock",
            poetry(&extras),
            told,
        ),
        (
            "e/poetry-listed",
            &plain,
            "poetry.lock",
            poetry(&format!("{extras}{tomli}")),
            &[],
        ),
        (
            "e/poetry-nested",
            &plain,
            "poetry.lock",
            poetry(&format!("{nested}{tomli}")),
            told,
        ),
        // Poetry lists every extra that pulls in something.
        ("e/poetry-none", &plain, "poetry.lock", poetry(&other), &[]),
    ];
    let made = cases
        .iter()
        .map(|(id, app, path, lock, _)| repo(&dir, id, &[("pyproject.toml", app), (path, lock)]));
    // The other places of a build requirement.
    let cfg = "[metadata]\nname = app\n\n[options]\nsetup_requires =\n    versioneer[toml]\n\n[options.extras_require]\ndev = versioneer\n";
    let plugin = "[tool.poetry]\nname = \"app\"\n\n[tool.poetry.requires-plugins]\nversioneer = { version = \"*\", extras = [\"toml\"] }\n\n[tool.poetry.dependencies]\nversioneer = \"*\"\n";
    let hatch = "[project]\nname = \"app\"\ndependencies = [\"versioneer\"]\n\n[tool.hatch.build.hooks.custom]\ndependencies = [\"versioneer[toml]\"]\n";
    let places = [
        ("e/setup-cfg", "setup.cfg", cfg),
        ("e/plugin", "pyproject.toml", plugin),
        ("e/hatch", "pyproject.toml", hatch),
    ];
    let bare_lock = uv("", &bare);
    let more =
        places.map(|(id, path, text)| repo(&dir, id, &[(path, text), ("uv.lock", &bare_lock)]));
    // These are not read, so no name is told.
    let setup = "from setuptools import setup\nsetup(name=\"app\", setup_requires=[\"versioneer[toml]\"], install_requires=[\"versioneer\"])\n";
    let setup = [("setup.py", setup), ("uv.lock", &bare_lock)];
    let setup = [repo(&dir, "e/setup-py", &setup)];
    let f = build(&dir, made.chain(more).chain(setup).collect());
    let core = core_on(&f, &f.graph, &["e/setup-py"], Arm::Full);
    let args = json!({"coordinate": "pypi:tomli", "include_transitive": true});
    let a = ask(&core, "lf_deps_dependents", args);
    assert_eq!(reasons(&a), ["indirect_not_read"], "{a}");
    let ids = cases.iter().map(|(id, .., names)| (*id, *names));
    for (id, names) in ids.chain(places.map(|(id, ..)| (id, told))) {
        let core = core_on(&f, &f.graph, &[id], Arm::Full);
        let args = json!({"coordinate": "pypi:tomli", "include_transitive": true});
        let a = ask(&core, "lf_deps_dependents", args);
        let want = if names.is_empty() {
            vec![]
        } else {
            vec![REASON]
        };
        assert_eq!(reasons(&a), want, "{id}: {a}");
        if let Some(h) = hint(&a, REASON) {
            assert!(h.contains(&format!("({})", names.join(", "))), "{id}: {h}");
        }
    }
}

/// A build environment is not the one that a lockfile is for: the version that
/// is locked for something else says nothing of a build requirement.
#[test]
fn a_locked_version_is_not_that_of_a_build_requirement() {
    let dir = fixture_dir();
    let app = |build: &str, dev: &str| {
        format!(
            "[build-system]\nrequires = [\"setuptools{build}\"]\n\n[project]\nname = \"app\"\nversion = \"1\"\n\n[dependency-groups]\ndev = [\"{dev}\"]\n"
        )
    };
    let entry = |name: &str, version: &str, deps: &str| {
        format!(
            "[[package]]\nname = \"{name}\"\nversion = \"{version}\"\nsource = {{ registry = \"https://pypi.org/simple\" }}\ndependencies = [{deps}]\n\n"
        )
    };
    let lock = |dev: &str| {
        let root = format!(
            "version = 1\n\n[[package]]\nname = \"app\"\nversion = \"1\"\nsource = {{ editable = \".\" }}\n\n[package.dev-dependencies]\ndev = [{{ name = \"{dev}\" }}]\n\n"
        );
        let deep = entry("deep", "1.0", "");
        let setuptools = entry("setuptools", "75.0", "{ name = \"deep\" }");
        root + &entry("right", "1.0", "{ name = \"setuptools\" }") + &setuptools + &deep
    };
    let (declared, pulled) = (lock("setuptools"), lock("right"));
    let cases = [
        ("s/declared", app("", "setuptools"), &declared),
        ("s/pulled", app("", "right"), &pulled),
        ("s/below", app("<70", "right"), &pulled),
        ("s/below-too", app("<70", "setuptools"), &declared),
    ];
    let made = cases
        .iter()
        .map(|(id, app, lock)| repo(&dir, id, &[("pyproject.toml", app), ("uv.lock", lock)]));
    let f = build(&dir, made.collect());
    for (id, ..) in &cases {
        let core = core_on(&f, &f.graph, &[id], Arm::Full);
        let check = |c: &str, scope: &str, want: &str| {
            let (verdict, code) = depends(&core, id, c, scope);
            assert_eq!(verdict, want, "{id} {c} {scope}: {code}");
        };
        let bound = id.starts_with("s/below");
        // Each says what its own environment has.
        for (range, dev) in [("==75.0", "supported"), (">=80", "contradicted")] {
            let c = format!("pypi:setuptools@{range}");
            check(&c, "dev", dev);
            // Nothing in the files is a version of the build environment.
            let build = if bound {
                "contradicted"
            } else {
                "unverifiable"
            };
            check(&c, "build", build);
        }
        check("pypi:setuptools@==60.0", "build", "unverifiable");
        check("pypi:setuptools@==60.0", "dev", "contradicted");
        check("pypi:setuptools@==75.0", "all", "supported");
        check("pypi:setuptools@==60.0", "all", "unverifiable");
        let below = if bound { "supported" } else { "unverifiable" };
        check("pypi:setuptools@<70", "build", below);
        check("pypi:setuptools", "build", "supported");
        // Nor of what the build requirement pulls in.
        check("pypi:deep", "build", "unverifiable");
        check("pypi:deep", "dev", "supported");
        // A list of who uses a version does not leave the build out.
        for (range, found) in [(">=80", !bound), ("==75.0", true)] {
            let args = json!({"coordinate": "pypi:setuptools", "version_range": range});
            let a = ask(&core, "lf_deps_dependents", args);
            assert_eq!(rows(&a), u64::from(found), "{id} {range}: {a}");
        }
        let args = json!({"repo": id, "scope": "build", "include_lock_only": true});
        let a = ask(&core, "lf_deps_build_facts", args);
        let facts = a["ok"]["results"]["results"].to_string();
        assert!(!facts.contains("\"75.0\""), "{id}: {a}");
    }
}

/// The development of a project has what the project needs, and the reverse is
/// not so.
#[test]
fn a_version_for_development_is_not_that_of_the_project() {
    let dir = fixture_dir();
    let text = "[project]\nname = \"app\"\ndependencies = [\"left>=2\", \"right\"]\n\n[dependency-groups]\ndev = [\"left\", \"right==1.0\"]\n";
    let f = build(&dir, vec![repo(&dir, "g/app", &[("pyproject.toml", text)])]);
    let core = core_on(&f, &f.graph, &["g/app"], Arm::Full);
    for (c, scope, want) in [
        ("pypi:left@>=2", "runtime", "supported"),
        ("pypi:left@>=2", "dev", "supported"),
        ("pypi:right@==1.0", "dev", "supported"),
        ("pypi:right@==1.0", "runtime", "unverifiable"),
        ("pypi:right@==1.0", "all", "supported"),
        ("pypi:right@==2.0", "dev", "unverifiable"),
    ] {
        let (verdict, code) = depends(&core, "g/app", c, scope);
        assert_eq!(verdict, want, "{c} {scope}: {code}");
    }
}

/// Poetry takes one package from one of several entries, by platform or by
/// version of Python: each of them is told, and none is taken for all.
#[test]
fn every_entry_of_a_poetry_dependency_is_told() {
    let dir = fixture_dir();
    let app = |entries: &str| {
        format!(
            "[tool.poetry]\nname = \"app\"\nversion = \"1\"\n\n[tool.poetry.dependencies]\nleft = [{entries}]\n"
        )
    };
    const ONE: &str = "{ version = \"^1\", python = \"<3.10\" }";
    const TWO: &str = "{ version = \"^2\", python = \">=3.10\" }";
    const GIT: &str =
        "{ git = \"https://h.invalid/v_left.git\", rev = \"abc\", python = \">=3.10\" }";
    const SSH: &str = "{ git = \"git@h.invalid:v_left.git\", tag = \"v1\", platform = \"linux\" }";
    const HERE: &str = "{ path = \"libs/left\", platform = \"win32\" }";
    const AT: &str = "@ git+https://h.invalid/v_left.git@abc";
    let several = |n: usize, text: &str| vec![text.to_string(); n];
    let cases: [(&str, Vec<&str>, Vec<String>, bool); 6] = [
        (
            "v/git",
            vec![ONE, GIT],
            several(2, &format!("{AT} || ^1")),
            true,
        ),
        (
            "v/git-first",
            vec![GIT, ONE],
            several(2, &format!("{AT} || ^1")),
            true,
        ),
        (
            "v/ssh",
            vec![ONE, SSH],
            several(2, "@ git+git@h.invalid:v_left.git@v1 || ^1"),
            true,
        ),
        (
            "v/all",
            vec![ONE, TWO, GIT, HERE],
            several(3, &format!("{AT} || @ libs/left || ^1 || ^2")),
            true,
        ),
        (
            "v/bounds",
            vec![ONE, TWO],
            vec!["^1".into(), "^2".into()],
            false,
        ),
        ("v/one", vec![ONE], vec!["^1".into()], false),
    ];
    let left = "[project]\nname = \"left\"\nversion = \"3.0\"\n";
    let mut made = vec![repo(&dir, "v/left", &[("pyproject.toml", left)])];
    for (id, entries, ..) in &cases {
        let text = app(&entries.join(", "));
        let files = [
            ("pyproject.toml", text.as_str()),
            ("libs/left/pyproject.toml", left),
        ];
        made.push(repo(&dir, id, &files));
    }
    let f = build(&dir, made);
    for (id, _, want, placed) in &cases {
        let core = core_on(&f, &f.graph, &[id, "v/left"], Arm::Full);
        assert_eq!(&told(&core, "pypi:left", "declared"), want, "{id}");
        let one = *id == "v/one";
        for (range, plain) in [("<2", one), (">=1", !placed)] {
            let want = if plain { "supported" } else { "unverifiable" };
            let (verdict, why) = in_range(&core, id, "pypi:left", range, json!({}));
            // The other bound is outside of the first range.
            let not_two = *id == "v/bounds" && range == "<2";
            // Without a lockfile nothing says what else is used.
            let direct = json!({"include_lock_only": false});
            let (alone, _) = in_range(&core, id, "pypi:left", range, direct);
            let want = if not_two { "contradicted" } else { want };
            assert_eq!(alone, want, "{id} {range}: {why}");
            assert_ne!(verdict, "supported", "{id} {range}: {why}");
        }
        let (verdict, code) = depends(&core, id, "pypi:left@>=1", "runtime");
        let want = if *placed { "unverifiable" } else { "supported" };
        assert_eq!(verdict, want, "{id}: {code}");
        // The second bound is a build too.
        if *id == "v/bounds" {
            let (verdict, code) = depends(&core, id, "pypi:left@>=2,<3", "runtime");
            assert_eq!(verdict, "supported", "{id}: {code}");
        }
        // The repository of the git place has a dependent.
        let a = ask(&core, "lf_deps_impact", json!({"repo": "v/left"}));
        let found = a["ok"]["results"]["results"].to_string().contains(id);
        assert_eq!(found, *placed, "{id}: {a}");
    }
}

/// The entries of one package can differ in `optional`: it is there when one of
/// them is not.
#[test]
fn a_poetry_dependency_is_optional_when_each_entry_is() {
    let dir = fixture_dir();
    let app = |more: &str| {
        format!(
            "[tool.poetry]\nname = \"app\"\n\n[tool.poetry.dependencies]\nleft = [{{ url = \"https://h.invalid/l.whl\", optional = true, platform = \"linux\" }}, {{ version = \"^1\", platform = \"win32\"{more} }}]\n"
        )
    };
    let (some, all) = (app(""), app(", optional = true"));
    let made = [("z/some", &some), ("z/all", &all)];
    let made = made.map(|(id, t)| repo(&dir, id, &[("pyproject.toml", t)]));
    let f = build(&dir, made.into());
    for (id, scope) in [("z/some", "compile"), ("z/all", "optional")] {
        let core = core_on(&f, &f.graph, &[id], Arm::Full);
        let args = json!({"coordinate": "pypi:left"});
        let a = ask(&core, "lf_deps_dependents", args);
        let row = &a["ok"]["results"]["results"][0];
        assert_eq!(row["scopes"], json!([scope]), "{a}");
    }
}

/// uv installs what `override-dependencies` says instead of what a requirement
/// says. A lockfile has the outcome; without one it is not settled.
#[test]
fn an_override_of_uv_is_told_without_a_lockfile() {
    let dir = fixture_dir();
    let project = |name: &str| {
        format!("[project]\nname = \"{name}\"\nversion = \"1\"\ndependencies = [\"left>=1,<2\"]\n")
    };
    let uv = "\n[tool.uv]\noverride-dependencies = [\"Left==3.0\"]\n";
    let other = "\n[tool.uv]\noverride-dependencies = [\"right==3.0\"]\n";
    let workspace = "\n[tool.uv.workspace]\nmembers = [\"libs/*\"]\n";
    let lock = "version = 1\n\n[[package]]\nname = \"left\"\nversion = \"3.0\"\nsource = { registry = \"https://pypi.org/simple\" }\n";
    let own = project("app") + uv;
    let right = project("app") + other;
    let root = format!("[project]\nname = \"root\"\n{uv}{workspace}");
    let apart = format!("[project]\nname = \"root\"\n{uv}");
    let member = project("m");
    let files: [(&str, Texts<'_>, &str, &str); 5] = [
        (
            "o/own",
            vec![("pyproject.toml", &own)],
            "unverifiable",
            "unverifiable",
        ),
        (
            "o/locked",
            vec![("pyproject.toml", &own), ("uv.lock", lock)],
            "contradicted",
            "supported",
        ),
        (
            "o/right",
            vec![("pyproject.toml", &right)],
            "supported",
            "contradicted",
        ),
        (
            "o/member",
            vec![
                ("pyproject.toml", &root),
                ("libs/m/pyproject.toml", &member),
            ],
            "unverifiable",
            "unverifiable",
        ),
        // No workspace: the file above has no say.
        (
            "o/apart",
            vec![
                ("pyproject.toml", &apart),
                ("libs/m/pyproject.toml", &member),
            ],
            "supported",
            "contradicted",
        ),
    ];
    let made = files.iter().map(|(id, files, ..)| repo(&dir, id, files));
    let f = build(&dir, made.collect());
    for (id, _, below, three) in &files {
        let core = core_on(&f, &f.graph, &[id], Arm::Full);
        // Both are in the third one, and neither in the last.
        for (range, want) in [
            ("<2", below),
            ("==3.0", three),
            (">=1,<4", &"supported"),
            (">=4", &"contradicted"),
        ] {
            let direct = json!({"include_lock_only": false});
            let (verdict, why) = in_range(&core, id, "pypi:left", range, direct);
            assert_eq!(verdict, *want, "{id} {range}: {why}");
        }
    }
}

/// The repositories that `lf_deps_impact` lists for `publisher`.
fn dependents_of(core: &Core, publisher: &str) -> Vec<String> {
    let args = json!({"repo": publisher, "include_test": true, "include_other": true});
    let a = ask(core, "lf_deps_impact", args);
    assert!(reasons(&a).is_empty(), "{a}");
    let rows = a["ok"]["results"]["results"].as_array().unwrap().iter();
    let mut all: Vec<_> = rows
        .map(|r| r["repo"].as_str().unwrap().to_string())
        .collect();
    all.sort_unstable();
    all.dedup();
    all
}

const LEFT_PROJECT: &str = "[project]\nname = \"left\"\nversion = \"3.0\"\n";

/// One entry of Poetry is read as a list of them is: in each form it leads to
/// the repository or the project that it names.
#[test]
fn one_entry_of_poetry_gives_its_place_like_a_list() {
    let dir = fixture_dir();
    const URL: &str = "https://h.invalid/p_left.git";
    let app = |entry: &str| {
        format!(
            "[tool.poetry]\nname = \"app\"\nversion = \"1\"\n\n[tool.poetry.dependencies]\npython = \">=3.9\"\n{entry}\n"
        )
    };
    let git = |more: &str| format!("left = {{ git = \"{URL}\"{more} }}");
    // The entry, what is told of it, and whether it is the git repository.
    let cases: Vec<(&str, String, String, bool)> = vec![
        ("p/plain", git(""), format!("@ git+{URL}"), true),
        (
            "p/branch",
            git(", branch = \"feat/x\""),
            format!("@ git+{URL}@feat/x"),
            true,
        ),
        (
            "p/tag",
            git(", tag = \"left@1.2\""),
            format!("@ git+{URL}@left%401.2"),
            true,
        ),
        (
            "p/limited",
            git(", platform = \"linux\", extras = [\"toml\"]"),
            format!("@ git+{URL}"),
            true,
        ),
        (
            "p/table",
            format!("[tool.poetry.dependencies.left]\ngit = \"{URL}\"\nrev = \"abc\""),
            format!("@ git+{URL}@abc"),
            true,
        ),
        (
            "p/of-one",
            format!("left = [{{ git = \"{URL}\" }}]"),
            format!("@ git+{URL}"),
            true,
        ),
        (
            "p/group",
            format!("[tool.poetry.group.dev.dependencies]\nleft = {{ git = \"{URL}\" }}"),
            format!("@ git+{URL}"),
            true,
        ),
        (
            "p/ssh",
            "left = { git = \"ssh://git@h.invalid/p_left.git\", branch = \"feat/x\" }".into(),
            "@ git+ssh://git@h.invalid/p_left.git@feat/x".into(),
            true,
        ),
        (
            "p/url",
            "left = { url = \"https://h.invalid/left-1.0.whl\" }".into(),
            "@ https://h.invalid/left-1.0.whl".into(),
            false,
        ),
        (
            "p/file",
            "left = { file = \"dist/left-1.0.whl\" }".into(),
            "@ dist/left-1.0.whl".into(),
            false,
        ),
        (
            "p/path",
            "left = { path = \"libs/left\" }".into(),
            "(none)".into(),
            false,
        ),
        (
            "p/below",
            "left = { path = \"libs/\", subdirectory = \"left\" }".into(),
            "(none)".into(),
            false,
        ),
        ("p/version", "left = \"^1\"".into(), "^1".into(), false),
    ];
    let mut made = vec![repo(&dir, "p/left", &[("pyproject.toml", LEFT_PROJECT)])];
    let texts: Vec<_> = cases.iter().map(|(_, e, ..)| app(e)).collect();
    for ((id, ..), text) in cases.iter().zip(&texts) {
        let files = [
            ("pyproject.toml", text.as_str()),
            ("libs/left/pyproject.toml", LEFT_PROJECT),
        ];
        made.push(repo(&dir, id, &files));
    }
    let f = build(&dir, made);
    for (id, _, want, from_git) in &cases {
        let core = core_on(&f, &f.graph, &[id, "p/left"], Arm::Full);
        assert_eq!(
            &told(&core, "pypi:left", "declared"),
            std::slice::from_ref(want),
            "{id}"
        );
        let found = dependents_of(&core, "p/left");
        assert_eq!(
            found.contains(&id.to_string()),
            *from_git,
            "{id}: {found:?}"
        );
        // Only the plain version is one of the registry.
        let (verdict, why) = depends(&core, id, "pypi:left@>=1,<2", "all");
        let plain = *id == "p/version";
        let want = if plain { "supported" } else { "unverifiable" };
        assert_eq!(verdict, want, "{id}: {why}");
        let a = ask(&core, "lf_deps_dependencies", json!({"repo": id}));
        let hidden = &a["ok"]["results"]["hidden"]["internal"];
        // A version is looked for by the name, here in the same repository.
        let internal = ["p/path", "p/below", "p/version"].contains(id);
        assert_eq!(hidden, &json!(u64::from(internal)), "{id}: {a}");
    }
}

/// `git+URL@rev`: a revision can have a `/`, and the `@` before a host is none.
#[test]
fn a_git_revision_with_a_slash_leads_to_its_repository() {
    let dir = fixture_dir();
    let direct =
        |url: &str| format!("[project]\nname = \"app\"\ndependencies = [\"left @ {url}\"]\n");
    let source = |entry: &str| {
        format!(
            "[project]\nname = \"app\"\ndependencies = [\"left\"]\n\n[tool.uv.sources]\nleft = {{ {entry} }}\n"
        )
    };
    let http = "git = \"https://h.invalid/b_left.git\"";
    let texts = [
        ("b/none", direct("git+https://h.invalid/b_left.git")),
        ("b/plain", direct("git+https://h.invalid/b_left.git@main")),
        ("b/slash", direct("git+https://h.invalid/b_left.git@feat/x")),
        (
            "b/user",
            direct("git+https://me@h.invalid/b_left.git@feat/x#subdirectory=a/b"),
        ),
        ("b/user-only", direct("git+ssh://git@h.invalid/b_left.git")),
        ("b/ssh", direct("git+ssh://git@h.invalid/b_left.git@feat/x")),
        ("b/uv", source(&format!("{http}, branch = \"feat/x\""))),
        ("b/uv-tag", source(&format!("{http}, tag = \"left@1.0/x\""))),
        ("b/scp", source("git = \"git@h.invalid:b_left.git\"")),
        (
            "b/scp-rev",
            source("git = \"git@h.invalid:b_left.git\", rev = \"feat/x\""),
        ),
    ];
    let mut made = vec![repo(&dir, "b/left", &[("pyproject.toml", LEFT_PROJECT)])];
    made.extend(
        texts
            .iter()
            .map(|(id, t)| repo(&dir, id, &[("pyproject.toml", t)])),
    );
    let line = "-e git+https://h.invalid/b_left.git@feat/x#egg=left\n";
    made.push(repo(&dir, "b/pip", &[("requirements.txt", line)]));
    let f = build(&dir, made);
    let core = core_on(&f, &f.graph, &["b/*"], Arm::Full);
    let mut want: Vec<_> = texts.iter().map(|(id, _)| id.to_string()).collect();
    want.push("b/pip".into());
    want.sort_unstable();
    assert_eq!(dependents_of(&core, "b/left"), want);
}

/// Poetry takes a package that `[project]` or `[dependency-groups]` lists from
/// the place that its own table of the same group names.
#[test]
fn a_place_in_poetrys_table_is_that_of_the_project_too() {
    let dir = fixture_dir();
    let git = "left = { git = \"https://h.invalid/j_left.git\" }";
    let path = "left = { path = \"libs/left\" }";
    let main = "[tool.poetry.dependencies]\n";
    let of = |project: &str, table: &str| {
        format!("[project]\nname = \"app\"\nversion = \"1\"\n{project}\n\n{table}\n")
    };
    let one = "dependencies = [\"left>=1\"]";
    let extra = "\n[project.optional-dependencies]\nx = [\"left>=1\"]";
    let group = "\n[dependency-groups]\ndev = [\"left>=1\"]\nall = [{ include-group = \"dev\" }]";
    let dev = format!("[tool.poetry.group.Dev.dependencies]\n{git}");
    let old = format!("[tool.poetry.dev-dependencies]\n{git}");
    let at = "@ git+https://h.invalid/j_left.git";
    let both = format!(">=1 {at}");
    // The values that are told, and whether the bound alone is one of them.
    let cases = [
        ("j/git", of(one, &format!("{main}{git}")), vec![at, &both]),
        (
            "j/extra",
            of(extra, &format!("{main}{git}")),
            vec![at, &both],
        ),
        ("j/group", of(group, &dev), vec![at, &both]),
        ("j/dev", of(group, &old), vec![at, &both]),
        // The version of the project is in the bound.
        (
            "j/path",
            of(one, &format!("{main}{path}")),
            vec!["(none)", ">=1"],
        ),
        // Poetry holds the project to the bound, whatever its version is.
        (
            "j/dynamic",
            of(one, &format!("{main}{}", path.replace("/left", "/dynamic"))),
            vec!["(none)", ">=1"],
        ),
        // Another entry says nothing of the place.
        (
            "j/version",
            of(one, &format!("{main}left = \"^1\"")),
            vec![">=1", "^1"],
        ),
    ];
    let dynamic = LEFT_PROJECT.replace("version = \"3.0\"", "dynamic = [\"version\"]");
    let mut made = vec![repo(&dir, "j/left", &[("pyproject.toml", LEFT_PROJECT)])];
    for (id, text, _) in &cases {
        let files = [
            ("pyproject.toml", text.as_str()),
            ("libs/left/pyproject.toml", LEFT_PROJECT),
            ("libs/dynamic/pyproject.toml", &dynamic),
        ];
        made.push(repo(&dir, id, &files));
    }
    let f = build(&dir, made);
    for (id, _, want) in &cases {
        let core = core_on(&f, &f.graph, &[id, "j/left"], Arm::Full);
        let mut found = told(&core, "pypi:left", "declared");
        found.dedup();
        let mut want_sorted = want.clone();
        want_sorted.sort_unstable();
        found.sort_unstable();
        assert_eq!(found, want_sorted, "{id}");
        let placed = want.contains(&at);
        let (verdict, why) = depends(&core, id, "pypi:left@>=1", "all");
        let want = if placed { "unverifiable" } else { "supported" };
        assert_eq!(verdict, want, "{id}: {why}");
        let found = dependents_of(&core, "j/left");
        assert_eq!(found.contains(&id.to_string()), placed, "{id}: {found:?}");
    }
}

/// From version 2 on Poetry installs what `[project]` lists, and its own table
/// only says more of that; an older one reads the table alone. A package that
/// only the table names is told, and not taken for certain.
#[test]
fn a_package_that_only_poetrys_table_names_is_not_certain() {
    let dir = fixture_dir();
    let of = |project: &str, tables: &str| {
        format!("[project]\nname = \"app\"\nversion = \"1\"\n{project}\n\n{tables}\n")
    };
    let table = "[tool.poetry.dependencies]\nleft = \"^1\"";
    let optional = "[tool.poetry.dependencies]\nleft = { version = \"^1\", optional = true }";
    let git = "[tool.poetry.dependencies]\nleft = { git = \"https://h.invalid/o_left.git\" }";
    let dev = "[tool.poetry.group.dev.dependencies]\nleft = \"^1\"";
    let limited = "[tool.poetry.dependencies]\nleft = { version = \"^1\", platform = \"win32\" }";
    let right = "dependencies = [\"right\"]";
    let extras = "[project.optional-dependencies]\nx = [\"right\"]";
    let dynamic = "dynamic = [\"dependencies\"]";
    let cases = [
        ("o/listed", of(right, table), false),
        ("o/extras", of(extras, table), false),
        ("o/git", of(right, git), false),
        (
            "o/group",
            of("[dependency-groups]\ndev = [\"right\"]", dev),
            false,
        ),
        // The two are for different platforms.
        (
            "o/apart",
            of(
                "dependencies = [\"left>=2; sys_platform == 'linux'\"]",
                limited,
            ),
            false,
        ),
        // The project leaves some of them to the table.
        (
            "o/dynamic",
            of(&format!("{dynamic}\n{extras}"), table),
            true,
        ),
        (
            "o/dynamic-listed",
            of(&format!("{dynamic}\n{right}"), table),
            false,
        ),
        (
            "o/dynamic-extra",
            of(
                &format!("dynamic = [\"optional-dependencies\"]\n{right}"),
                optional,
            ),
            true,
        ),
        // Nothing is listed there, or not in this group.
        ("o/empty", of("dependencies = []", table), true),
        ("o/other-group", of(right, dev), true),
        ("o/both", of("dependencies = [\"left\"]", table), true),
        (
            "o/both-limited",
            of("dependencies = [\"left\"]", limited),
            true,
        ),
    ];
    let mut made = vec![repo(&dir, "o/left", &[("pyproject.toml", LEFT_PROJECT)])];
    made.extend(
        cases
            .iter()
            .map(|(id, t, _)| repo(&dir, id, &[("pyproject.toml", t)])),
    );
    let f = build(&dir, made);
    for (id, _, certain) in &cases {
        let core = core_on(&f, &f.graph, &[id, "o/left"], Arm::Full);
        // It has its row in each case.
        let args = json!({"coordinate": "pypi:left"});
        assert_eq!(rows(&ask(&core, "lf_deps_dependents", args)), 1, "{id}");
        let want = if *certain {
            "supported"
        } else {
            "unverifiable"
        };
        for c in ["pypi:left", "pypi:left@>=1,<2"] {
            let (verdict, why) = depends(&core, id, c, "all");
            // A bound of `[project]` beside it is another one.
            if *id == "o/apart" && c == "pypi:left" {
                assert_eq!(verdict, "supported", "{id} {c}: {why}");
                continue;
            }
            assert_eq!(verdict, want, "{id} {c}: {why}");
        }
        let said = told(&core, "pypi:left", "declared").join(" ");
        assert_eq!(said.contains("not in [project]"), !certain, "{id}: {said}");
    }
}

/// `numpy` locked at three versions, for as many versions of Python: each is
/// used, also when the requirement fits only two of them or one.
#[test]
fn every_locked_version_of_a_package_is_found() {
    let dir = fixture_dir();
    let entry = |name: &str, version: &str, more: &str| {
        format!(
            "[[package]]\nname = \"{name}\"\nversion = \"{version}\"\nsource = {{ registry = \"https://pypi.org/simple\" }}\n{more}\n"
        )
    };
    let lock = |last: &str| {
        let needs = "dependencies = [{ name = \"numpy\" }]";
        let versions = ["2.0.2", "2.2.6"].map(|v| entry("numpy", v, "")).concat();
        format!(
            "version = 1\n\n{versions}{last}{}",
            entry("mid", "1.0", needs)
        )
    };
    let app = |bound: &str| {
        format!(
            "[project]\nname = \"app\"\nrequires-python = \">=3.9\"\ndependencies = [\"numpy{bound}\", \"mid\"]\n"
        )
    };
    let two = app(">=2.1; python_version >= '3.10'");
    let one = app(">=2.3; python_version >= '3.11'");
    let plain = lock(&entry("numpy", "2.3.5", ""));
    let fork = "[[package]]\nname = \"numpy\"\nversion = \"9.0\"\nsource = { git = \"https://h.invalid/n#a\" }\n\n";
    let forked = lock(&format!("{}{fork}", entry("numpy", "2.3.5", "")));
    let cases = [
        ("n/two", &two, &plain),
        ("n/one", &one, &plain),
        ("n/fork", &one, &forked),
    ];
    let made = cases
        .iter()
        .map(|(id, app, lock)| repo(&dir, id, &[("pyproject.toml", app), ("uv.lock", lock)]));
    let f = build(&dir, made.collect());
    for (id, ..) in &cases {
        let core = core_on(&f, &f.graph, &[id], Arm::Full);
        let who = |range: &str| {
            let args = json!({"coordinate": "pypi:numpy", "version_range": range});
            let a = ask(&core, "lf_deps_dependents", args);
            assert!(reasons(&a).is_empty(), "{a}");
            rows(&a)
        };
        for v in ["2.0.2", "2.2.6", "2.3.5"] {
            // The lockfile has it for certain.
            let c = format!("pypi:numpy@=={v}");
            assert_eq!(depends(&core, id, &c, "runtime").0, "supported", "{id} {v}");
            assert_eq!(who(&format!("=={v}")), 1, "{id} {v}");
        }
        // The one from git can be any version.
        let fork = *id == "n/fork";
        assert_eq!(who("==1.0"), u64::from(fork), "{id}");
        let claim = |c: &str| depends(&core, id, c, "runtime").0;
        assert_eq!(claim("pypi:numpy@==2.0.2"), "supported", "{id}");
        let none = if fork { "unverifiable" } else { "contradicted" };
        assert_eq!(claim("pypi:numpy@==1.0"), none, "{id}");
    }
    // The requirement itself is met by the last one alone.
    let core = core_on(&f, &f.graph, &["n/one"], Arm::Full);
    let subject = json!({"coordinate": "pypi:numpy@==2.0.2", "via": "direct"});
    let claim = json!({"kind": "depends_on", "repo": "n/one", "subject": subject});
    let a = ask(&core, "verify_claims", json!({"claims": [claim]}));
    assert_eq!(
        a["ok"]["results"][0]["verdict"],
        json!("contradicted"),
        "{a}"
    );
}

/// A requirements file is not what the lockfile beside it is for, so that the
/// same requirement in both files can have two versions.
#[test]
fn a_requirement_in_two_files_has_the_version_of_each() {
    let dir = fixture_dir();
    let app = "[project]\nname = \"app\"\ndependencies = [\"left>=1\"]\n";
    let lock = "version = 1\n\n[[package]]\nname = \"left\"\nversion = \"1.0\"\nsource = { registry = \"https://pypi.org/simple\" }\n";
    let files = [
        ("pyproject.toml", app),
        ("uv.lock", lock),
        ("requirements.txt", "left>=1\n"),
    ];
    let one = repo(&dir, "f/one", &files[..2]);
    // Here only another package has the one of the lockfile, which is from git.
    let compiled = "# This file was autogenerated by uv via the following command:\n#    uv pip compile requirements.in\nleft==1.0\n    # via -r requirements.in\n";
    let git = lock.replace(
        "registry = \"https://pypi.org/simple\"",
        "git = \"https://h.invalid/f#a\"",
    );
    let pinned = [
        ("pyproject.toml", "[project]\nname = \"app\"\n"),
        ("uv.lock", git.as_str()),
        ("requirements.txt", compiled),
    ];
    let two = repo(&dir, "f/two", &files);
    let f = build(&dir, vec![one, two, repo(&dir, "f/git", &pinned)]);
    let core = core_on(&f, &f.graph, &["f/git"], Arm::Full);
    let (verdict, why) = depends(&core, "f/git", "pypi:left@==2.0", "all");
    assert_eq!(
        (verdict.as_str(), why.as_str()),
        ("unverifiable", "fact_maybe")
    );
    for (id, want) in [("f/one", 0), ("f/two", 1)] {
        let core = core_on(&f, &f.graph, &[id], Arm::Full);
        let args = json!({"coordinate": "pypi:left", "version_range": "==2.0"});
        let a = ask(&core, "lf_deps_dependents", args);
        assert_eq!(rows(&a), want, "{id}: {a}");
    }
}

/// Two requirements on one line, of which the first is on another line too: the
/// second is not lost.
#[test]
fn a_second_bound_on_a_line_is_not_lost_beside_the_first_elsewhere() {
    let dir = fixture_dir();
    let app = "[project]\nname = \"app\"\ndependencies = [\n  \"left<2\",\n  \"left<2\", \"left>=3; sys_platform == 'win32'\",\n]\n";
    // Between two rows of the package there is one of another.
    let between = "left<2\nright==9.0\nleft<3\n";
    let made = vec![
        repo(&dir, "h/two", &[("pyproject.toml", app)]),
        repo(&dir, "h/between", &[("requirements.txt", between)]),
    ];
    let f = build(&dir, made);
    let core = core_on(&f, &f.graph, &["h/between"], Arm::Full);
    for (range, want) in [("==9.0", 0), ("==2.0", 1)] {
        let args = json!({"coordinate": "pypi:left", "version_range": range});
        let a = ask(&core, "lf_deps_dependents", args);
        assert_eq!(rows(&a), want, "{range}: {a}");
    }
    let core = core_on(&f, &f.graph, &["h/two"], Arm::Full);
    assert_eq!(told(&core, "pypi:left", "declared"), ["<2", "<2", ">=3"]);
    for (range, want) in [("<2", 1), ("==3.0", 1), ("==2.0", 0)] {
        let args = json!({"coordinate": "pypi:left", "version_range": range});
        let a = ask(&core, "lf_deps_dependents", args);
        assert_eq!(rows(&a), want, "{range}: {a}");
    }
}

/// Two build requirements for one package on one line, of which the second asks
/// for an extra.
#[test]
fn an_extra_beside_the_bare_name_on_one_line_is_told() {
    let dir = fixture_dir();
    let app = |requires: &str| {
        format!(
            "[build-system]\nrequires = [{requires}]\n\n[project]\nname = \"app\"\nversion = \"1\"\n\n[dependency-groups]\ndev = [\"left\"]\n"
        )
    };
    // The lockfile has each of these, and the guide says how many are looked
    // for: one that is over is told.
    let many: Vec<String> = (0..17).map(|i| format!("e{i:02}")).collect();
    let long = "x".repeat(65);
    let long_told = format!("left[{long}]");
    let listed = many.iter().chain([&long]);
    let listed: String = listed
        .map(|e| format!("{e} = [{{ name = \"right\" }}]\n"))
        .collect();
    let lock = "version = 1\n\n[[package]]\nname = \"left\"\nversion = \"1.0\"\nsource = { registry = \"https://pypi.org/simple\" }\n";
    let with_extras = format!("{lock}\n[package.optional-dependencies]\n{listed}");
    let cases = [
        (
            "q/after",
            app("\"left\", \"left[toml]\""),
            Some("left[toml]"),
        ),
        (
            "q/before",
            app("\"left[toml]\", \"left\""),
            Some("left[toml]"),
        ),
        (
            "q/two",
            app("\"left[a]\", \"left[b]\""),
            Some("left[a], left[b]"),
        ),
        ("q/none", app("\"left\", \"left\""), None),
        (
            "q/many",
            app(&format!("\"left[{}]\"", many.join(","))),
            Some("left[e16]"),
        ),
        (
            "q/long",
            app(&format!("\"left[{long}]\"")),
            Some(&long_told),
        ),
    ];
    let made = cases.iter().map(|(id, app, _)| {
        let lock = match ["q/many", "q/long"].contains(id) {
            true => with_extras.as_str(),
            false => lock,
        };
        repo(&dir, id, &[("pyproject.toml", app), ("uv.lock", lock)])
    });
    let f = build(&dir, made.collect());
    for (id, _, want) in &cases {
        let core = core_on(&f, &f.graph, &[id], Arm::Full);
        let args = json!({"coordinate": "pypi:deep", "include_transitive": true});
        let a = ask(&core, "lf_deps_dependents", args);
        let said = hint(&a, "build_requirements_not_read");
        assert_eq!(said.is_some(), want.is_some(), "{id}: {a}");
        assert_eq!(a["ok"]["complete"], json!(want.is_none()), "{id}: {a}");
        if let (Some(said), Some(names)) = (said, want) {
            assert!(said.contains(&format!("({names})")), "{id}: {said}");
        }
    }
}

/// No tool installs what is for versions of Python that the project leaves out.
#[test]
fn a_bound_for_other_versions_of_python_is_not_supported() {
    let dir = fixture_dir();
    let two = "\"left<2; python_version < '3.10'\", \"left>=2; python_version >= '3.10'\"";
    let project = |python: &str, deps: &str| {
        format!("[project]\nname = \"app\"\n{python}\ndependencies = [{deps}]\n")
    };
    let since = "requires-python = \">=3.11\"";
    let poetry = "[tool.poetry]\nname = \"app\"\n\n[tool.poetry.dependencies]\npython = \"^3.11\"\nleft = [{ version = \"<2\", python = \"<3.10\" }, { version = \">=2\", python = \">=3.10\" }]\n";
    let markers = "[tool.poetry]\nname = \"app\"\n\n[tool.poetry.dependencies]\npython = \"^3.11\"\nleft = [{ version = \"<2\", markers = \"python_version < '3.10'\" }, { version = \">=2\", markers = \"python_version >= '3.10'\" }]\n";
    let table = poetry.replace("python = \"^3.11\"\n", "");
    let table = format!("[project]\nname = \"app\"\n{since}\n\n{table}");
    let git = "git = \"https://h.invalid/w_left.git\"";
    let place = poetry.replace("version = \"<2\"", git);
    let list = "left<2; python_version < '3.10'\n    left>=2; python_version >= '3.10'";
    let cfg = format!(
        "[metadata]\nname = app\n\n[options]\npython_requires = >=3.11\ninstall_requires =\n    {list}\n"
    );
    let setup = format!(
        "from setuptools import setup\nsetup(name=\"app\", python_requires=\">=3.11\", install_requires=[{two}])\n"
    );
    let cases: Vec<(&str, &str, String, bool)> = vec![
        ("w/project", "pyproject.toml", project(since, two), true),
        ("w/poetry", "pyproject.toml", poetry.into(), true),
        ("w/markers", "pyproject.toml", markers.into(), true),
        // The project says the versions of Python for the table too.
        ("w/table", "pyproject.toml", table, true),
        // The place is for older versions only.
        ("w/place", "pyproject.toml", place, true),
        ("w/cfg", "setup.cfg", cfg, true),
        ("w/setup", "setup.py", setup, true),
        // Both can be installed here.
        ("w/any", "pyproject.toml", project("", two), false),
        (
            "w/older",
            "pyproject.toml",
            project("requires-python = \">=3.9\"", two),
            false,
        ),
    ];
    let mut made: Vec<_> = cases
        .iter()
        .map(|(id, path, text, _)| repo(&dir, id, &[(path, text)]))
        .collect();
    let only = project(since, "\"left<2; python_version < '3.10'\"");
    made.push(repo(&dir, "w/only", &[("pyproject.toml", &only)]));
    let url = "left @ git+https://h.invalid/w_left.git ; python_version < '3.10'";
    let url = project(since, &format!("\"{url}\""));
    made.push(repo(&dir, "w/url", &[("pyproject.toml", &url)]));
    let locked = "version = 1\n\n[[package]]\nname = \"right\"\nversion = \"1.0\"\nsource = { registry = \"https://pypi.org/simple\" }\n";
    let with = project(since, "\"left<2; python_version < '3.10'\", \"right\"");
    let files = [("pyproject.toml", with.as_str()), ("uv.lock", locked)];
    made.push(repo(&dir, "w/locked", &files));
    let build_only = format!(
        "[build-system]\nrequires = [\"left<2; python_version < '3.10'\"]\n\n{}",
        project(since, "")
    );
    made.push(repo(&dir, "w/build", &[("pyproject.toml", &build_only)]));
    let lib = [("pyproject.toml", "[project]\nname = \"lib\"\n")];
    made.push(repo(&dir, "w/left", &lib));
    let f = build(&dir, made);
    // No version of Python has the place.
    let core = core_on(&f, &f.graph, &["w/place", "w/left"], Arm::Full);
    assert!(dependents_of(&core, "w/left").is_empty());
    for (id, .., out) in &cases {
        let core = core_on(&f, &f.graph, &[id], Arm::Full);
        let (verdict, why) = depends(&core, id, "pypi:left@<2", "all");
        let want = if *out { "unverifiable" } else { "supported" };
        assert_ne!(verdict == "supported", *out, "{id} {want}: {why}");
        assert_eq!(depends(&core, id, "pypi:left@>=2", "all").0, "supported");
        assert_eq!(depends(&core, id, "pypi:left", "all").0, "supported");
        // Beside the other one it says nothing of the versions in use.
        let direct = json!({"include_lock_only": false});
        let (verdict, why) = in_range(&core, id, "pypi:left", ">=2", direct);
        let every = if *out { "supported" } else { "contradicted" };
        // A setup.cfg or a setup.py alone is not known in full.
        assert_eq!(verdict, every, "{id}: {why}");
        let args = json!({"coordinate": "pypi:left", "version_range": "==1.0"});
        let a = ask(&core, "lf_deps_dependents", args);
        assert_eq!(rows(&a), u64::from(!out), "{id}: {a}");
        // The value that is shown is that of the other one.
        let a = ask(
            &core,
            "lf_deps_dependents",
            json!({"coordinate": "pypi:left"}),
        );
        let value = &a["ok"]["results"]["results"][0]["resolved"]["value"];
        assert_eq!(value, &json!(if *out { ">=2" } else { "<2" }), "{id}: {a}");
        let args = json!({"coordinate": "pypi:left", "range": ">=2", "include_lock_only": false});
        let a = ask(&core, "lf_deps_resolved_versions", args);
        assert!(reasons(&a).is_empty(), "{id}: {a}");
    }
    // Nothing else asks for it: no version is said, and no use of it.
    for id in ["w/only", "w/url"] {
        let core = core_on(&f, &f.graph, &[id, "w/left"], Arm::Full);
        for c in ["pypi:left", "pypi:left@<2", "pypi:left@>=2"] {
            assert_eq!(depends(&core, id, c, "all").0, "unverifiable", "{id} {c}");
        }
        assert!(dependents_of(&core, "w/left").is_empty(), "{id}");
    }
    let core = core_on(&f, &f.graph, &["w/only"], Arm::Full);
    let args = json!({"coordinate": "pypi:left", "version_range": "==1.0"});
    let a = ask(&core, "lf_deps_dependents", args);
    assert_eq!(
        a["ok"]["results"]["results"][0]["version_unknown"],
        json!(true)
    );
    // A lockfile without it still lists every package.
    let core = core_on(&f, &f.graph, &["w/locked"], Arm::Full);
    let args = json!({"coordinate": "pypi:deep", "include_transitive": true});
    let a = ask(&core, "lf_deps_dependents", args);
    assert!(reasons(&a).is_empty(), "{a}");
    // What builds the project can be another Python.
    let core = core_on(&f, &f.graph, &["w/build"], Arm::Full);
    assert_eq!(
        depends(&core, "w/build", "pypi:left@<2", "build").0,
        "supported"
    );
}

/// A pyproject.toml that was not read has no say in a member of a workspace
/// whose root is nearer; it has one where no root takes the project in.
#[test]
fn an_unread_file_above_the_root_of_a_workspace_is_not_told() {
    let dir = fixture_dir();
    let member = "[project]\nname = \"m\"\ndependencies = [\"left==1.0\"]\n";
    let root = |members: &str| {
        format!("[project]\nname = \"root\"\n\n[tool.uv.workspace]\nmembers = [\"{members}\"]\n")
    };
    let lock = "version = 1\n\n[[package]]\nname = \"left\"\nversion = \"1.0\"\nsource = { registry = \"https://pypi.org/simple\" }\n";
    const BROKEN: &str = "[tool.uv.sources\n";
    let (takes, leaves) = (root("libs/*"), root("apps/*"));
    let at = "sub/libs/a/pyproject.toml";
    let cases = [
        ("y/above", "pyproject.toml", &takes, true),
        // It is between the two, or no member.
        ("y/between", "sub/libs/pyproject.toml", &takes, false),
        ("y/not-in", "pyproject.toml", &leaves, false),
    ];
    let made = cases.iter().map(|(id, broken, root, _)| {
        let files = [
            (*broken, BROKEN),
            ("sub/pyproject.toml", root.as_str()),
            (at, member),
            ("sub/libs/a/uv.lock", lock),
        ];
        repo(&dir, id, &files)
    });
    let f = build(&dir, made.collect());
    for (id, broken, _, settled) in &cases {
        let core = core_on(&f, &f.graph, &[id], Arm::Full);
        for module in ["sub/libs/a", "sub/libs/a/", at] {
            for indirect in [false, true] {
                let args = json!({"repo": id, "module": module, "include_lock_only": indirect});
                let a = ask(&core, "lf_deps_build_facts", args);
                assert_eq!(reasons(&a).is_empty(), *settled, "{id} {module}: {a}");
                let more = json!({"module": module, "include_lock_only": indirect});
                let (verdict, why) = in_range(&core, id, "pypi:left", "==1.0", more);
                let want = if *settled {
                    "supported"
                } else {
                    "unverifiable"
                };
                assert_eq!(verdict, want, "{id} {module}: {why}");
            }
        }
        // A question about the repository names the file all the same, and so
        // does one about the folder it is in.
        for args in [json!({"repo": id}), json!({"repo": id, "module": broken})] {
            let a = ask(&core, "lf_deps_build_facts", args);
            assert!(
                hint(&a, "manifest_not_read").unwrap().contains(broken),
                "{a}"
            );
        }
    }
}

/// uv and Poetry have one version of a package in an environment: the place
/// that one requirement names is that of the others too.
#[test]
fn a_place_of_one_requirement_is_told_at_the_others() {
    let dir = fixture_dir();
    let lib = LEFT_PROJECT.replace("left", "lib");
    let git = "left @ git+https://h.invalid/t_left.git";
    let deps = |list: &str, more: &str| {
        format!("[project]\nname = \"app\"\ndependencies = [{list}]\n\n{more}\n")
    };
    let dev = "[dependency-groups]\ndev = [\"left>=2\"]";
    let poetry = "[tool.poetry]\nname = \"app\"\n\n[tool.poetry.dependencies]\nleft = \"^1\"\n\n[tool.poetry.group.dev.dependencies]\nleft = { git = \"https://h.invalid/t_left.git\" }\n";
    let workspace = "[tool.uv.workspace]\nmembers = [\"libs/*\"]\n";
    let own = "[tool.uv.sources]\nleft = { git = \"https://h.invalid/t_left.git\" }\n";
    let a = deps("\"left\"", own);
    let b = deps("\"left>=2\"", "");
    let root = deps("", workspace);
    let one = |text: String| vec![("pyproject.toml", text)];
    type Case<'t> = (&'t str, Vec<(&'t str, String)>, bool);
    let cases: Vec<Case<'_>> = vec![
        ("t/group", one(deps(&format!("\"{git}\""), dev)), true),
        ("t/poetry", one(poetry.into()), true),
        (
            "t/members",
            vec![
                ("pyproject.toml", root),
                ("libs/a/pyproject.toml", a.clone()),
                ("libs/b/pyproject.toml", b.clone()),
            ],
            true,
        ),
        // These have nothing in common.
        (
            "t/apart",
            vec![("a/pyproject.toml", a), ("b/pyproject.toml", b)],
            false,
        ),
        (
            "t/build",
            one(format!(
                "[build-system]\nrequires = [\"{git}\"]\n\n{}",
                deps("\"left>=2\"", "")
            )),
            false,
        ),
    ];
    let mut made = vec![repo(&dir, "t/left", &[("pyproject.toml", &lib)])];
    for (id, files, _) in &cases {
        let files: Vec<_> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
        made.push(repo(&dir, id, &files));
    }
    let f = build(&dir, made);
    for (id, _, shared) in &cases {
        let core = core_on(&f, &f.graph, &[id, "t/left"], Arm::Full);
        let c = match *id == "t/poetry" {
            true => "pypi:left@>=1,<2",
            false => "pypi:left@>=2",
        };
        let (verdict, why) = depends(&core, id, c, "all");
        let want = if *shared { "unverifiable" } else { "supported" };
        assert_eq!(verdict, want, "{id}: {why}");
        // The edge leads to the repository of the place, whichever is first.
        let a = ask(&core, "lf_deps_dependencies", json!({"repo": id}));
        assert!(a.to_string().contains("t/left"), "{id}: {a}");
        if *id != "t/build" {
            assert_eq!(dependents_of(&core, "t/left"), [*id], "{id}");
        }
        if *id == "t/poetry" {
            let place = "@ git+https://h.invalid/t_left.git";
            let both = format!("^1 || {place}");
            assert_eq!(told(&core, "pypi:left", "declared"), [place, &both]);
        }
    }
}

/// `override-dependencies` and `constraint-dependencies` of uv can name a place
/// too, and a source counts before both.
#[test]
fn a_place_in_an_override_of_uv_is_told() {
    let dir = fixture_dir();
    let project = |uv: &str| {
        format!(
            "[project]\nname = \"app\"\nrequires-python = \">=3.11\"\ndependencies = [\"left>=1\"]\n\n[tool.uv]\n{uv}\n"
        )
    };
    let at = "left @ git+https://h.invalid/u_left.git";
    let other = "[tool.uv.sources]\nleft = { git = \"https://h.invalid/u_other.git\" }";
    let index = "[tool.uv.sources]\nleft = { index = \"own\" }";
    let texts = [
        (
            "u/override",
            project(&format!("override-dependencies = [\"{at}\"]")),
            vec!["u/left"],
            ">=1 @ git+https://h.invalid/u_left.git",
        ),
        (
            "u/some",
            project(&format!(
                "override-dependencies = [\"{at} ; sys_platform == 'linux'\"]"
            )),
            vec!["u/left"],
            ">=1 @ git+https://h.invalid/u_left.git || >=1",
        ),
        (
            "u/constraint",
            project(&format!("constraint-dependencies = [\"{at}\"]")),
            vec!["u/left"],
            ">=1 @ git+https://h.invalid/u_left.git",
        ),
        (
            "u/source",
            project(&format!("override-dependencies = [\"{at}\"]\n{other}")),
            vec!["u/other"],
            ">=1 @ git+https://h.invalid/u_other.git",
        ),
        ("u/index", project(index), vec![], ">=1"),
        // Of the two sources one is for no Python of the project.
        (
            "u/older",
            project(
                "[tool.uv.sources]\nleft = [{ git = \"https://h.invalid/u_left.git\", marker = \"python_version < '3.10'\" }, { git = \"https://h.invalid/u_other.git\", marker = \"python_version >= '3.10'\" }]",
            ),
            vec!["u/other"],
            ">=1 @ git+https://h.invalid/u_other.git || >=1",
        ),
        // A build has an environment of its own, without the overrides.
        (
            "u/build",
            format!(
                "[build-system]\nrequires = [\"left>=1\"]\n\n[tool.uv]\noverride-dependencies = [\"{at}\"]\n"
            ),
            vec![],
            ">=1",
        ),
        (
            "u/url",
            project("override-dependencies = [\"left<3\"]").replace("left>=1", at),
            vec![],
            "(none)",
        ),
        (
            "u/bound",
            project("override-dependencies = [\"left<3\"]"),
            vec![],
            ">=1",
        ),
    ];
    // Under other names, so that only a place leads to one of the two.
    let [first, second] = ["lib", "other"].map(|n| LEFT_PROJECT.replace("left", n));
    let mut made = vec![
        repo(&dir, "u/left", &[("pyproject.toml", &first)]),
        repo(&dir, "u/other", &[("pyproject.toml", &second)]),
    ];
    made.extend(
        texts
            .iter()
            .map(|(id, t, ..)| repo(&dir, id, &[("pyproject.toml", t)])),
    );
    // The root decides for its members, also over a source of theirs when the
    // override has one there; and an override brings back what a marker left out.
    let member = "[project]\nname = \"m\"\nrequires-python = \">=3.11\"\ndependencies = [\"left>=1; python_version < '3.10'\"]\n";
    let root = |uv: &str| {
        format!(
            "{}\n[tool.uv.workspace]\nmembers = [\"libs/*\"]\n",
            project(uv).replace("\"left>=1\"", "")
        )
    };
    let own = format!("{member}\n[tool.uv.sources]\nleft = {{ path = \"../left\" }}\n");
    let over = root(&format!("override-dependencies = [\"left\"]\n{other}"));
    let gone = root(other);
    // An override without a place takes the package from the registry.
    let plain = root("override-dependencies = [\"left\"]");
    let elsewhere = format!(
        "{}\n[tool.uv.sources]\nleft = {{ git = \"https://h.invalid/u_left.git\" }}\n",
        member.replace("; python_version < '3.10'", "")
    );
    let members = [
        ("u/root", &over, member, vec!["u/other"]),
        ("u/root-own", &over, own.as_str(), vec!["u/other"]),
        ("u/root-none", &gone, member, vec![]),
        ("u/root-plain", &plain, elsewhere.as_str(), vec![]),
        ("u/root-same", &gone, elsewhere.as_str(), vec!["u/left"]),
    ];
    for (id, root, m, _) in &members {
        let files = [
            ("pyproject.toml", root.as_str()),
            ("libs/m/pyproject.toml", m),
        ];
        made.push(repo(&dir, id, &files));
    }
    let f = build(&dir, made);
    let wants = texts.iter().map(|(id, _, w, _)| (id, w));
    for (id, want) in wants.chain(members.iter().map(|(id, .., w)| (id, w))) {
        let core = core_on(&f, &f.graph, &[id, "u/left", "u/other"], Arm::Full);
        for publisher in ["u/left", "u/other"] {
            let found = dependents_of(&core, publisher);
            assert_eq!(
                !found.is_empty(),
                want.contains(&publisher),
                "{id} {publisher}"
            );
        }
    }
    for (id, _, _, said) in &texts {
        let core = core_on(&f, &f.graph, &[id], Arm::Full);
        let mut all = told(&core, "pypi:left", "declared");
        all.dedup();
        assert_eq!(all, [*said], "{id}");
    }
}

/// A source of uv counts before the URL of the requirement itself; where it is
/// for some platforms only, both are told.
#[test]
fn a_source_of_uv_counts_before_the_url_of_the_requirement() {
    let dir = fixture_dir();
    let app = |more: &str| {
        format!(
            "[project]\nname = \"app\"\ndependencies = [\"left @ git+https://h.invalid/k_left.git\"]\n\n[tool.uv.sources]\nleft = {{ git = \"https://h.invalid/k_other.git\"{more} }}\n"
        )
    };
    let (all, some) = (app(""), app(", marker = \"sys_platform == 'linux'\""));
    let [first, second] = ["lib", "other"].map(|n| LEFT_PROJECT.replace("left", n));
    let f = build(
        &dir,
        vec![
            repo(&dir, "k/left", &[("pyproject.toml", &first)]),
            repo(&dir, "k/other", &[("pyproject.toml", &second)]),
            repo(&dir, "k/all", &[("pyproject.toml", &all)]),
            repo(&dir, "k/some", &[("pyproject.toml", &some)]),
        ],
    );
    let core = core_on(&f, &f.graph, &["k/*"], Arm::Full);
    assert_eq!(dependents_of(&core, "k/left"), ["k/some"]);
    assert_eq!(dependents_of(&core, "k/other"), ["k/all", "k/some"]);
}

/// The verdict of a claim that `repo` declares `c` in `scope` itself, and its
/// code.
fn declares(core: &Core, repo: &str, c: &str, scope: &str) -> (String, String) {
    let subject = json!({"coordinate": c, "scope": scope, "via": "direct"});
    let claim = json!({"kind": "depends_on", "repo": repo, "subject": subject});
    let a = ask(core, "verify_claims", json!({"claims": [claim]}));
    let r = &a["ok"]["results"][0];
    let of = |k: &str| r[k].as_str().unwrap_or_else(|| panic!("{a}")).to_string();
    (of("verdict"), of("reason_code"))
}

/// A note on where a package with a known name comes from, or on the root of a
/// workspace, says nothing of any other package.
#[test]
fn a_note_on_one_package_leaves_the_others_certain() {
    let dir = fixture_dir();
    let project = |name: &str, more: &str| {
        format!("[project]\nname = \"{name}\"\nversion = \"1\"\ndependencies = [\"left\"]\n{more}")
    };
    let workspace = "\n[tool.uv.workspace]\nmembers = [\"libs/*\"]\n";
    let root = project("root", workspace);
    let member = project("m", "");
    let computed = "[project]\nname = \"m\"\ndynamic = [\"dependencies\"]\n";
    let poetry = |entry: &str| {
        format!("[tool.poetry]\nname = \"app\"\n\n[tool.poetry.dependencies]\nleft = {entry}\n")
    };
    let places: Vec<String> = (0..6)
        .map(|i| {
            format!(
                "{{ git = \"https://h.invalid/p{i}\", marker = \"platform_machine == 'm{i}'\" }}"
            )
        })
        .collect();
    let places = format!("[{}]", places.join(", "));
    let source = |s: &str| format!("\n[tool.uv.sources]\nleft = {s}\n");
    let wheel = "[tool.uv.sources]\nleft = { path = \"left-1.0-py3-none-any.whl\" }\n";
    let far = root.replace(
        "name = \"root\"",
        "name = \"root\"\nrequires-python = \">=3.9\"",
    );
    let shared = format!("{root}{}", source(&places));
    let one = |text: String| vec![("pyproject.toml", text)];
    let at = |text: &str, m: &str| {
        vec![
            ("backend/pyproject.toml", text.to_string()),
            ("backend/libs/a/pyproject.toml", m.to_string()),
        ]
    };
    let npm = (
        "web/package.json",
        "{\"name\": \"web\", \"dependencies\": {\"react\": \"18\"}}",
    );
    let lock = "version = 1\n\n[[package]]\nname = \"left\"\nversion = \"1.0\"\nsource = { git = \"https://h.invalid/p0\" }\n";
    let cases = [
        ("n/workspace", at(&root, &member), true),
        ("n/python", at(&far, &member), true),
        // What a member leaves to its build is still told.
        ("n/computed", at(&root, computed), false),
        (
            "n/wheel",
            one(poetry("{ file = \"left-1.0-py3-none-any.whl\" }")),
            true,
        ),
        (
            "n/folder",
            one(poetry("{ path = \"../left\", develop = true }")),
            true,
        ),
        (
            "n/below",
            one(poetry("{ path = \"vendor\", subdirectory = \"left\" }")),
            true,
        ),
        (
            "n/uv-wheel",
            one(project("app", &format!("\n{wheel}"))),
            true,
        ),
        ("n/many", one(project("app", &source(&places))), true),
        (
            "n/many-poetry",
            one(poetry(&places.replace("marker", "markers"))),
            true,
        ),
        ("n/many-shared", at(&shared, &member), true),
        (
            "n/many-locked",
            vec![
                ("pyproject.toml", project("app", &source(&places))),
                ("uv.lock", lock.into()),
            ],
            true,
        ),
        // A file without a name can be of any package.
        (
            "n/unnamed",
            vec![("requirements.txt", "./dist/some-1.0.whl\n".into())],
            false,
        ),
    ];
    let made = cases.iter().map(|(id, files, _)| {
        let mut files: Vec<_> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
        files.push(npm);
        repo(&dir, id, &files)
    });
    let f = build(&dir, made.collect());
    for (id, _, settled) in &cases {
        let core = core_on(&f, &f.graph, &[id], Arm::Full);
        for c in ["pypi:absent", "npm:absent"] {
            for scope in ["runtime", "all"] {
                let (verdict, code) = declares(&core, id, c, scope);
                let want = if *settled {
                    "contradicted"
                } else {
                    "unverifiable"
                };
                assert_eq!(verdict, want, "{id} {c} {scope}: {code}");
            }
        }
        assert_eq!(declares(&core, id, "npm:react", "runtime").0, "supported");
        if *id != "n/computed" && *id != "n/unnamed" {
            assert_eq!(declares(&core, id, "pypi:left", "runtime").0, "supported");
        }
        // Where the package comes from is still told as not known.
        if id.starts_with("n/many") {
            let a = ask(&core, "lf_deps_dependencies", json!({"repo": id}));
            assert!(hint(&a, "computed_dependency").is_some(), "{id}: {a}");
            let args = json!({"coordinate": "pypi:left", "include_transitive": true});
            let a = ask(&core, "lf_deps_dependents", args);
            assert!(hint(&a, "indirect_not_read").is_some(), "{id}: {a}");
            let more = json!({"include_lock_only": false});
            let (verdict, why) = in_range(&core, id, "pypi:left", ">=0", more);
            assert_eq!(verdict, "unverifiable", "{id}: {why}");
        }
    }
}

/// A requirement that no version of Python of the project has is not one for
/// running it because another group has the package.
#[test]
fn a_package_left_out_at_run_time_is_not_supported_by_another_group() {
    let dir = fixture_dir();
    let project = |deps: &str, more: &str| {
        format!(
            "[project]\nname = \"app\"\nrequires-python = \">=3.11\"\ndependencies = [{deps}]\n\n{more}\n"
        )
    };
    let old = "\"left; python_version < '3.11'\"";
    let dev = "[dependency-groups]\ndev = [\"left>=1\"]";
    let tool = "[dependency-groups]\ndev = [\"tool\"]";
    let poetry = "[tool.poetry]\nname = \"app\"\n\n[tool.poetry.dependencies]\npython = \"^3.11\"\nleft = { version = \"*\", python = \"<3.11\" }\n\n[tool.poetry.group.dev.dependencies]\nleft = \">=1\"\n";
    let entry = |name: &str, more: &str| {
        format!(
            "\n[[package]]\nname = \"{name}\"\nversion = \"2.0\"\nsource = {{ registry = \"https://pypi.org/simple\" }}\n{more}"
        )
    };
    let lock = |deps: &str, dev: &str, more: &str| {
        format!(
            "version = 1\nrequires-python = \">=3.11\"\n\n[[package]]\nname = \"app\"\nversion = \"0\"\nsource = {{ virtual = \".\" }}\ndependencies = [{deps}]\n\n[package.dev-dependencies]\ndev = [{{ name = \"{dev}\" }}]\n{}{more}",
            entry("left", "")
        )
    };
    let needs = "dependencies = [{ name = \"left\" }]\n";
    let by_dev = lock("", "left", "");
    let by_tool = lock("", "tool", &entry("tool", needs));
    let by_main = lock("{ name = \"tool\" }", "left", &entry("tool", needs));
    let both = format!("{old}, \"tool\"");
    let cases = [
        ("o/plain", project(old, dev), None, false),
        ("o/poetry", poetry.into(), None, false),
        ("o/locked", project(old, dev), Some(by_dev.as_str()), false),
        ("o/tool", project(old, tool), Some(by_tool.as_str()), false),
        // The package comes along with another one.
        ("o/along", project(&both, dev), Some(by_main.as_str()), true),
    ];
    let made = cases.iter().map(|(id, text, lock, _)| {
        let mut files = vec![("pyproject.toml", text.as_str())];
        files.extend(lock.map(|l| ("uv.lock", l)));
        repo(&dir, id, &files)
    });
    let f = build(&dir, made.collect());
    for (id, _, lock, runs) in &cases {
        let core = core_on(&f, &f.graph, &[id], Arm::Full);
        let want = if *runs { "supported" } else { "unverifiable" };
        for c in ["pypi:left", "pypi:left@>=1"] {
            let (verdict, code) = depends(&core, id, c, "runtime");
            assert_eq!(verdict, want, "{id} {c}: {code}");
            // It is there for development.
            if c == "pypi:left" || lock.is_some() {
                assert_eq!(depends(&core, id, c, "dev").0, "supported", "{id} {c}");
            }
        }
        let (verdict, code) = declares(&core, id, "pypi:left", "runtime");
        assert_eq!(verdict, "unverifiable", "{id}: {code}");
    }
}

/// uv locks a workspace for the versions of Python that each of its projects
/// is for.
#[test]
fn a_workspace_is_for_the_pythons_of_every_project_in_it() {
    let dir = fixture_dir();
    let project = |name: &str, python: &str, deps: &str| {
        let python = match python.is_empty() {
            true => String::new(),
            false => format!("requires-python = \"{python}\"\n"),
        };
        format!("[project]\nname = \"{name}\"\n{python}dependencies = [{deps}]\n")
    };
    let two = "\"left<2; python_version < '3.10'\", \"left>=2; python_version >= '3.10'\"";
    let workspace = "\n[tool.uv.workspace]\nmembers = [\"libs/*\"]\n";
    let root = |python: &str| project("root", python, "") + workspace;
    let member = project("m", ">=3.9", two);
    let apart = root(">=3.11").replace("libs/*", "apps/*");
    let sources = format!(
        "{member}\n[tool.uv.sources]\nleft = [{{ git = \"https://h.invalid/j_left.git\", marker = \"python_version < '3.10'\" }}]\n"
    );
    let virtual_root = workspace.to_string();
    let sibling = project("n", ">=3.12", "");
    let cases = [
        ("j/root", root(">=3.11"), member.clone(), None, true),
        (
            "j/sibling",
            virtual_root.clone(),
            member.clone(),
            Some(sibling.clone()),
            true,
        ),
        ("j/none", virtual_root, member.clone(), None, false),
        ("j/unread", root("what"), member.clone(), None, false),
        // It is no member.
        ("j/apart", apart, member.clone(), None, false),
        ("j/source", root(">=3.11"), sources, None, true),
        // No version of Python is left, which uv refuses.
        ("j/refused", root("<3.8"), member.clone(), None, false),
        // The root is for fewer versions because of a member.
        (
            "j/of-root",
            project("root", ">=3.9", two) + workspace,
            sibling,
            None,
            true,
        ),
    ];
    let mut made = vec![repo(
        &dir,
        "j/left",
        &[("pyproject.toml", "[project]\nname = \"lib\"\n")],
    )];
    for (id, root, m, n, _) in &cases {
        for (prefix, under) in [("", ""), ("backend/", "/below")] {
            let at = |p: &str| format!("{prefix}{p}");
            let paths = [
                at("pyproject.toml"),
                at("libs/m/pyproject.toml"),
                at("libs/n/pyproject.toml"),
            ];
            let mut files = vec![(paths[0].as_str(), root.as_str()), (&paths[1], m.as_str())];
            files.extend(n.as_ref().map(|n| (paths[2].as_str(), n.as_str())));
            made.push(repo(&dir, &format!("{id}{under}"), &files));
        }
    }
    let f = build(&dir, made);
    for (id, .., out) in &cases {
        for under in ["", "/below"] {
            let id = format!("{id}{under}");
            let core = core_on(&f, &f.graph, &[&id, "j/left"], Arm::Full);
            let (verdict, code) = depends(&core, &id, "pypi:left@<2", "runtime");
            assert_eq!(verdict == "supported", !out, "{id}: {verdict} {code}");
            let direct = json!({"include_lock_only": false});
            let (verdict, why) = in_range(&core, &id, "pypi:left", ">=2", direct);
            let want = if *out { "supported" } else { "contradicted" };
            assert_eq!(verdict, want, "{id}: {why}");
            assert!(dependents_of(&core, "j/left").is_empty(), "{id}");
        }
    }
}

/// Of two versions of a package in a lockfile each has the scope of what needs
/// it.
#[test]
fn each_locked_version_has_a_scope_of_its_own() {
    let dir = fixture_dir();
    let poetry = "[tool.poetry]\nname = \"app\"\n\n[tool.poetry.dependencies]\npython = \"^3.11\"\nleft = { version = \"^1\", markers = \"sys_platform == 'linux'\" }\n\n[tool.poetry.group.test.dependencies]\nleft = { version = \"^3\", markers = \"sys_platform != 'linux'\" }\n";
    let wide = poetry.replace("version = \"^1\"", "version = \"*\"");
    let entry = |name: &str, version: &str, more: &str| {
        format!("[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n{more}\n")
    };
    let end =
        |v: &str| format!("[metadata]\nlock-version = \"{v}\"\npython-versions = \"^3.11\"\n");
    let new = |two: &str| {
        let one = entry("left", "1.5", "groups = [\"main\"]\n");
        one + &entry("left", "3.0", &format!("groups = [{two}]\n")) + &end("2.1")
    };
    let old = entry("left", "1.5", "") + &entry("left", "3.0", "");
    let needs = |bound: &str| {
        entry(
            "tool",
            "1.0",
            &format!("[package.dependencies]\nleft = \"{bound}\"\n"),
        )
    };
    let with_tool = poetry.replace("\n[tool.poetry.group", "tool = \"*\"\n\n[tool.poetry.group");
    let uv = "[project]\nname = \"app\"\nrequires-python = \">=3.11\"\ndependencies = [\"left<2; sys_platform == 'linux'\"]\n\n[dependency-groups]\ntest = [\"left>=3; sys_platform != 'linux'\"]\n";
    let from = "source = { registry = \"https://pypi.org/simple\" }";
    let uv_lock = format!(
        "version = 1\nrequires-python = \">=3.11\"\n\n[[package]]\nname = \"app\"\nversion = \"0\"\nsource = {{ virtual = \".\" }}\ndependencies = [{{ name = \"left\", version = \"1.5\", {from} }}]\n\n[package.dev-dependencies]\ntest = [{{ name = \"left\", version = \"3.0\", {from} }}]\n\n{}{}",
        entry("left", "1.5", from),
        entry("left", "3.0", from)
    );
    // Poetry lists a group that needs an entry for no version of Python too.
    let limited = |main: &str| {
        let two =
            "\"main\", \"test\"]\nmarkers = { main = MARK, test = \"sys_platform != 'linux'\" }\n#";
        new(&two.replace("MARK", main))
    };
    let category = entry("left", "1.5", "category = \"main\"\n")
        + &entry("left", "3.0", "category = \"dev\"\n")
        + &end("1.1");
    let cases = [
        ("q/groups", poetry, "poetry.lock", new("\"test\""), false),
        // Poetry from 2.3 on installs both versions with the project, and 1.8 to
        // 2.2 the one that it asks for.
        (
            "q/both",
            poetry,
            "poetry.lock",
            new("\"main\", \"test\""),
            false,
        ),
        (
            "q/bounds",
            poetry,
            "poetry.lock",
            old.clone() + &end("2.0"),
            false,
        ),
        // The bound of the project has both, and Poetry takes the highest.
        (
            "q/wide",
            &wide,
            "poetry.lock",
            old.clone() + &end("2.0"),
            true,
        ),
        (
            "q/needs-old",
            &with_tool,
            "poetry.lock",
            old.clone() + &needs(">=1,<2") + &end("2.0"),
            false,
        ),
        (
            "q/needs-new",
            &with_tool,
            "poetry.lock",
            old.clone() + &needs(">=3") + &end("2.0"),
            true,
        ),
        ("q/uv", uv, "uv.lock", uv_lock, false),
        (
            "q/empty",
            poetry,
            "poetry.lock",
            limited("\"<empty>\""),
            false,
        ),
        (
            "q/older",
            poetry,
            "poetry.lock",
            limited("\"python_version < '3.10'\""),
            false,
        ),
        (
            "q/newer",
            poetry,
            "poetry.lock",
            limited("\"python_version < '3.12'\""),
            false,
        ),
        ("q/category", poetry, "poetry.lock", category, false),
    ];
    let made = cases
        .iter()
        .map(|(id, text, path, lock, _)| repo(&dir, id, &[("pyproject.toml", text), (path, lock)]));
    let f = build(&dir, made.collect());
    for (id, .., runs) in &cases {
        let core = core_on(&f, &f.graph, &[id], Arm::Full);
        let (verdict, code) = depends(&core, id, "pypi:left@>=3", "runtime");
        assert_eq!(verdict == "supported", *runs, "{id}: {verdict} {code}");
        assert_eq!(
            depends(&core, id, "pypi:left@>=3", "dev").0,
            "supported",
            "{id}"
        );
        let (verdict, code) = depends(&core, id, "pypi:left@<2", "runtime");
        let want = match *id {
            "q/wide" => "contradicted",
            // Together with the tool no version will do where the project
            // asks for this one.
            "q/needs-new" => "unverifiable",
            _ => "supported",
        };
        assert_eq!(verdict, want, "{id}: {code}");
    }
}

/// The rest of what a lockfile and a requirement say of one scope.
#[test]
fn what_is_locked_for_one_scope_is_not_said_of_another() {
    let dir = fixture_dir();
    const FROM: &str = "source = { registry = \"https://pypi.org/simple\" }";
    let entry = |name: &str, version: &str, more: &str| {
        format!("[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n{more}\n\n")
    };
    let project = |deps: &str, more: &str| {
        format!(
            "[project]\nname = \"app\"\nrequires-python = \">=3.11\"\ndependencies = [{deps}]\n\n{more}\n"
        )
    };
    // A uv.lock: what the project and its group need, and the other packages.
    let uv = |main: &str, dev: &str, all: &[String]| {
        let own = format!(
            "source = {{ virtual = \".\" }}\ndependencies = [{main}]\n\n[package.dev-dependencies]\ndev = [{dev}]"
        );
        format!(
            "version = 1\nrequires-python = \">=3.11\"\n\n{}{}",
            entry("app", "0", &own),
            all.concat()
        )
    };
    let end =
        |v: &str| format!("[metadata]\nlock-version = \"{v}\"\npython-versions = \"^3.11\"\n");
    let poetry = |main: &str, dev: &str| {
        format!(
            "[tool.poetry]\nname = \"app\"\n\n[tool.poetry.dependencies]\npython = \"^3.11\"\n{main}\n\n[tool.poetry.group.dev.dependencies]\n{dev}\n"
        )
    };
    let one = |v: &str| entry("left", v, FROM);
    let two = [one("1.5"), one("3.0")].concat();
    let pinned = |v: &str| format!("{{ name = \"left\", version = \"{v}\", {FROM} }}");
    let needs =
        |name: &str, what: &str| entry(name, "1.0", &format!("{FROM}\ndependencies = [{what}]"));
    let left = "{ name = \"left\" }";
    let dev = |list: &str| format!("[dependency-groups]\ndev = [{list}]");
    let tool = "{ name = \"tool\" }";
    let by_tool = [one("2.0"), needs("tool", left)];
    let member =
        "[project]\nname = \"m\"\nrequires-python = \">=3.11\"\ndependencies = [\"tool\"]\n";
    let workspace = "[tool.uv.workspace]\nmembers = [\"libs/*\"]\n";
    let of_member = format!(
        "{}{}",
        uv("", "", &by_tool).replace(
            "[[package]]\nname = \"app\"",
            "[manifest]\nmembers = [\"app\", \"m\"]\n\n[[package]]\nname = \"app\""
        ),
        entry(
            "m",
            "0",
            &format!("source = {{ virtual = \"libs/m\" }}\ndependencies = [{tool}]")
        )
    );
    let need = |what: &str| entry("tool", "1.0", &format!("[package.dependencies]\n{what}\n"));
    type Ask<'t> = (&'t str, &'t str, &'t str, &'t str);
    type Case<'t> = (&'t str, Vec<(&'t str, String)>, Vec<Ask<'t>>);
    let cases: Vec<Case<'_>> = vec![
        (
            // Another package needs at run time what is declared for dev.
            "v/along",
            vec![
                (
                    "pyproject.toml",
                    project("\"tool\"", &dev("\"left>=1\", \"left<3\"")),
                ),
                ("uv.lock", uv(tool, left, &by_tool)),
            ],
            vec![
                ("any", "pypi:left", "runtime", "supported edge"),
                ("any", "pypi:left@>=2", "runtime", "supported path"),
                ("any", "pypi:left", "dev", "supported edge"),
                (
                    "direct",
                    "pypi:left",
                    "runtime",
                    "unverifiable unmodelled_mention",
                ),
                (
                    "direct",
                    "pypi:left@>=2",
                    "runtime",
                    "unverifiable unmodelled_mention",
                ),
                ("direct", "pypi:left", "dev", "supported edge"),
            ],
        ),
        (
            // What runs is there for the development too.
            "v/runs",
            vec![
                ("pyproject.toml", project("\"tool\"", "")),
                ("uv.lock", uv(tool, "", &by_tool)),
            ],
            vec![
                ("any", "pypi:left", "dev", "supported path"),
                ("any", "pypi:left", "runtime", "supported path"),
            ],
        ),
        (
            // The bound for development is for no Python of the project.
            "v/other",
            vec![(
                "pyproject.toml",
                project("\"left>=2\"", &dev("\"left<2; python_version < '3.11'\"")),
            )],
            vec![
                ("direct", "pypi:left@>=2", "dev", "unverifiable no_fact"),
                ("any", "pypi:left@>=2", "dev", "supported edge"),
                ("direct", "pypi:left@>=2", "runtime", "supported edge"),
            ],
        ),
        (
            "v/nobody",
            vec![(
                "pyproject.toml",
                project(
                    "\"left<2; python_version < '3.11'\", \"left<3; python_version < '3.10'\"",
                    "",
                ),
            )],
            vec![(
                "any",
                "pypi:left@<2",
                "runtime",
                "unverifiable fact_unresolved",
            )],
        ),
        (
            // Nor is this one, and the lockfile has what is there.
            "v/replaced",
            vec![
                (
                    "pyproject.toml",
                    project("\"tool\", \"left==1.5; python_version < '3.11'\"", ""),
                ),
                ("uv.lock", uv(tool, "", &by_tool)),
            ],
            vec![
                (
                    "any",
                    "pypi:left@<2",
                    "runtime",
                    "contradicted fact_outside",
                ),
                ("any", "pypi:left@>=2", "runtime", "supported edge"),
            ],
        ),
        (
            // Each of the two packages needs one of the two versions.
            "v/exact",
            vec![
                ("pyproject.toml", project("\"tool\"", &dev("\"kit\""))),
                (
                    "uv.lock",
                    uv(
                        tool,
                        "{ name = \"kit\" }",
                        &[
                            two.clone(),
                            needs("tool", &pinned("1.5")),
                            needs("kit", &pinned("3.0")),
                        ],
                    ),
                ),
            ],
            vec![
                ("any", "pypi:left@<2", "runtime", "supported path"),
                ("any", "pypi:left@>=3", "dev", "supported path"),
            ],
        ),
        (
            // The bound of the project has both; its entry says which it is.
            "v/own",
            vec![
                (
                    "pyproject.toml",
                    project(
                        "\"left>=1; sys_platform == 'linux'\"",
                        &dev("\"left; sys_platform != 'linux'\""),
                    ),
                ),
                ("uv.lock", uv(&pinned("1.5"), &pinned("3.0"), &[two])),
            ],
            vec![("any", "pypi:left@<2", "runtime", "supported edge")],
        ),
        (
            // There is no platform where the project has the second package.
            "v/apart",
            vec![
                (
                    "pyproject.toml",
                    project("\"kit; sys_platform == 'linux'\"", &dev("\"left\"")),
                ),
                (
                    "uv.lock",
                    uv(
                        "{ name = \"kit\", marker = \"sys_platform == 'linux'\" }",
                        left,
                        &[
                            one("1.0"),
                            needs(
                                "kit",
                                "{ name = \"left\", marker = \"sys_platform == 'win32'\" }",
                            ),
                        ],
                    ),
                ),
            ],
            vec![
                (
                    "any",
                    "pypi:left",
                    "runtime",
                    "unverifiable route_unchecked",
                ),
                ("any", "pypi:left", "dev", "supported edge"),
            ],
        ),
        (
            "v/apart-poetry",
            vec![
                (
                    "pyproject.toml",
                    poetry(
                        "tool = { version = \"*\", markers = \"sys_platform == 'linux'\" }",
                        "left = \"*\"",
                    ),
                ),
                (
                    "poetry.lock",
                    entry("left", "1.0", "")
                        + &need(
                            "left = { version = \"*\", markers = \"sys_platform == 'win32'\" }",
                        )
                        + &end("2.0"),
                ),
            ],
            vec![(
                "any",
                "pypi:left",
                "runtime",
                "unverifiable route_unchecked",
            )],
        ),
        (
            // One marker, and the same one twice.
            "v/together",
            vec![
                (
                    "pyproject.toml",
                    project(
                        "\"kit; sys_platform == 'linux'\"",
                        &dev("\"left\", \"deep\""),
                    ),
                ),
                (
                    "uv.lock",
                    uv(
                        "{ name = \"kit\", marker = \"sys_platform == 'linux'\" }",
                        &format!("{left}, {{ name = \"deep\" }}"),
                        &[
                            one("1.0"),
                            entry("deep", "1.0", FROM),
                            needs(
                                "kit",
                                "{ name = \"left\", marker = \"sys_platform == 'linux'\" }, { name = \"deep\" }",
                            ),
                        ],
                    ),
                ),
            ],
            vec![
                ("any", "pypi:left", "runtime", "supported edge"),
                ("any", "pypi:deep", "runtime", "supported edge"),
            ],
        ),
        (
            // On two platforms, of which one has the second package.
            "v/either",
            vec![
                (
                    "pyproject.toml",
                    poetry(
                        "tool = [{ version = \"*\", markers = \"sys_platform == 'linux'\" }, { version = \">=1\", markers = \"sys_platform == 'win32'\" }]",
                        "left = \"*\"",
                    ),
                ),
                (
                    "poetry.lock",
                    entry("left", "1.0", "")
                        + &need(
                            "left = { version = \"*\", markers = \"sys_platform == 'win32'\" }",
                        )
                        + &end("2.0"),
                ),
            ],
            vec![("any", "pypi:left", "runtime", "supported edge")],
        ),
        (
            "v/list",
            vec![
                (
                    "pyproject.toml",
                    poetry(
                        "tool = { version = \"*\", markers = \"sys_platform == 'linux'\" }",
                        "left = \"*\"",
                    ),
                ),
                (
                    "poetry.lock",
                    entry("left", "1.0", "")
                        + &need(
                            "left = [{ version = \"*\", markers = \"sys_platform == 'win32'\" }, { version = \">=1\", markers = \"sys_platform == 'linux'\" }]",
                        )
                        + &end("2.0"),
                ),
            ],
            vec![("any", "pypi:left", "runtime", "supported edge")],
        ),
        (
            // The second way to it has no marker.
            "v/ways",
            vec![
                (
                    "pyproject.toml",
                    project("\"a; sys_platform == 'linux'\", \"b\"", &dev("\"left\"")),
                ),
                (
                    "uv.lock",
                    uv(
                        "{ name = \"a\", marker = \"sys_platform == 'linux'\" }, { name = \"b\" }",
                        left,
                        &[
                            one("1.0"),
                            needs("a", "{ name = \"c\" }"),
                            needs("b", "{ name = \"c\" }"),
                            needs(
                                "c",
                                "{ name = \"left\", marker = \"sys_platform == 'win32'\" }",
                            ),
                        ],
                    ),
                ),
            ],
            vec![("any", "pypi:left", "runtime", "supported edge")],
        ),
        (
            "v/member",
            vec![
                ("pyproject.toml", project("", workspace)),
                ("libs/m/pyproject.toml", member.into()),
                ("uv.lock", of_member),
            ],
            vec![("any", "pypi:left", "runtime", "supported path")],
        ),
        (
            // The lockfile is older than what needs the package.
            "v/older",
            vec![
                ("pyproject.toml", poetry("tool = \"*\"", "")),
                (
                    "poetry.lock",
                    entry("left", "1.0", "") + &need("left = \">=2\"") + &end("2.0"),
                ),
            ],
            vec![("any", "pypi:left", "runtime", "supported path")],
        ),
        (
            "v/python",
            vec![
                ("pyproject.toml", poetry("tool = \"*\"", "kit = \"*\"")),
                (
                    "poetry.lock",
                    entry("left", "1.0", "")
                        + &need(
                            "left = { version = \"*\", markers = \"python_version < '3.10'\" }",
                        )
                        + &need("left = \"*\"").replace("tool", "kit")
                        + &end("2.0"),
                ),
            ],
            vec![
                (
                    "any",
                    "pypi:left",
                    "runtime",
                    "unverifiable route_unchecked",
                ),
                ("any", "pypi:left", "dev", "supported path"),
            ],
        ),
        (
            // An extra is not installed for the development.
            "v/extra",
            vec![
                ("pyproject.toml", poetry("tool = \"*\"", "")),
                (
                    "poetry.lock",
                    entry("left", "1.0", "")
                        .replace("\n\n", "\noptional = true\ngroups = [\"main\"]\nmarkers = \"extra == \\\"web\\\"\"\n\n")
                        + &entry("tool", "1.0", "groups = [\"main\"]")
                        + &end("2.1"),
                ),
            ],
            vec![
                ("any", "pypi:left", "runtime", "supported path"),
                ("any", "pypi:left", "dev", "unverifiable route_unchecked"),
            ],
        ),
        (
            // No version of Python is for both: uv refuses it.
            "v/refused",
            vec![
                (
                    "pyproject.toml",
                    project("", workspace).replace(">=3.11", "==3.7.*"),
                ),
                (
                    "libs/m/pyproject.toml",
                    member.replace("\"tool\"", "\"left; python_version >= '3.12'\""),
                ),
            ],
            vec![("any", "pypi:left", "runtime", "supported edge")],
        ),
    ];
    let made = cases.iter().map(|(id, files, _)| {
        let files: Vec<_> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
        repo(&dir, id, &files)
    });
    let f = build(&dir, made.collect());
    let mut wrong: Vec<String> = Vec::new();
    for (id, _, asks) in &cases {
        let core = core_on(&f, &f.graph, &[id], Arm::Full);
        for (via, c, scope, want) in asks {
            let (verdict, code) = match *via {
                "direct" => declares(&core, id, c, scope),
                _ => depends(&core, id, c, scope),
            };
            let got = format!("{verdict} {code}");
            if got != *want {
                wrong.push(format!("{id} {via} {c} {scope}: {got}, not {want}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    let core = core_on(&f, &f.graph, &["v/own"], Arm::Full);
    let a = ask(
        &core,
        "lf_deps_dependents",
        json!({"coordinate": "pypi:left"}),
    );
    let locked = a["ok"]["results"]["results"][0]["locked"].as_array();
    let scopes: Vec<_> = locked
        .unwrap()
        .iter()
        .map(|l| (&l["value"], &l["scope"]))
        .collect();
    let want = [("1.5", "compile"), ("3.0", "dev")].map(|(v, s)| (json!(v), json!(s)));
    assert_eq!(scopes, want.each_ref().map(|(v, s)| (v, s)), "{a}");
}

/// The rows of `c` for `scope` that `lf_deps_resolved_versions` has, and
/// whether it is complete.
fn versions(core: &Core, c: &str, scope: &str) -> (Vec<String>, bool) {
    let a = ask(
        core,
        "lf_deps_resolved_versions",
        json!({"coordinate": c, "scope": scope}),
    );
    let rows = a["ok"]["results"]["results"].as_array();
    let rows = rows.unwrap_or_else(|| panic!("{a}")).iter();
    let mut all: Vec<String> = rows
        .map(|r| r["build"]["value"].as_str().unwrap().to_string())
        .collect();
    all.sort_unstable();
    (all, a["ok"]["complete"] == json!(true))
}

/// The versions that the lockfile has of `c`, each with its scope, as
/// `lf_deps_dependents` tells them.
fn locked(core: &Core, c: &str) -> Vec<String> {
    let args = json!({"coordinate": c, "include_transitive": true});
    let a = ask(core, "lf_deps_dependents", args);
    let rows = a["ok"]["results"]["results"].as_array();
    let rows = rows.unwrap_or_else(|| panic!("{a}")).iter();
    let facts = rows.flat_map(|r| r["locked"].as_array().into_iter().flatten());
    let of = |f: &Value, k: &str| f[k].as_str().unwrap().to_string();
    let mut all: Vec<String> = facts
        .map(|f| format!("{} {}", of(f, "value"), of(f, "scope")))
        .collect();
    all.sort_unstable();
    all
}

const PYPI: &str = "source = { registry = \"https://pypi.org/simple\" }";

/// An entry of a `uv.lock`.
fn uv_entry(name: &str, version: &str, more: &str) -> String {
    format!("[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n{PYPI}\n{more}\n")
}

/// The start of a `uv.lock` with the entry of the project `app`.
fn uv_app(python: &str, top: &str, own: &str) -> String {
    format!(
        "version = 1\nrevision = 3\nrequires-python = \"{python}\"\n{top}\n[[package]]\nname = \"app\"\nversion = \"0\"\nsource = {{ virtual = \".\" }}\n{own}\n"
    )
}

/// A need in a `uv.lock`: a name, a version and a marker, each of the last two
/// may be empty.
fn uv_need(name: &str, version: &str, marker: &str) -> String {
    let mut all = format!("{{ name = \"{name}\"");
    if !version.is_empty() {
        all += &format!(", version = \"{version}\", {PYPI}");
    }
    if !marker.is_empty() {
        all += &format!(", marker = \"{marker}\"");
    }
    all + " }"
}

fn app(python: &str, deps: &str, more: &str) -> String {
    format!(
        "[project]\nname = \"app\"\nversion = \"0\"\nrequires-python = \"{python}\"\ndependencies = [{deps}]\n\n{more}\n"
    )
}

/// What the lockfile of a project has for each scope.
#[derive(Default)]
struct Locked<'t> {
    id: &'t str,
    files: Vec<(&'t str, String)>,
    /// The package, and its versions with their scopes.
    has: Vec<(&'t str, &'t [&'t str])>,
    /// `via`, the coordinate, the scope and the verdict.
    says: Vec<(&'t str, &'t str, &'t str, &'t str)>,
}

/// Every tool says the same of each version and scope: the rows of
/// `lf_deps_dependents` are those of `lf_deps_resolved_versions` and
/// `lf_deps_build_facts`, and a claim about one of them is supported.
fn check_locked(cases: &[Locked<'_>]) {
    let dir = fixture_dir();
    let made = cases.iter().map(|c| {
        let files: Vec<_> = c.files.iter().map(|(p, t)| (*p, t.as_str())).collect();
        repo(&dir, c.id, &files)
    });
    let f = build(&dir, made.collect());
    let mut wrong: Vec<String> = Vec::new();
    for case in cases {
        let id = case.id;
        let core = core_on(&f, &f.graph, &[id], Arm::Full);
        for (c, want) in &case.has {
            let c = &format!("pypi:{c}");
            let got = locked(&core, c);
            if got != *want {
                wrong.push(format!("{id} {c}: {got:?}, not {want:?}"));
            }
            let args = json!({"repo": id, "coordinate": c, "include_lock_only": true});
            let facts = ask(&core, "lf_deps_build_facts", args).to_string();
            for row in got.iter().filter(|r| r.contains("; not installed")) {
                let (version, scope) = (row.split(';').next().unwrap(), row.rsplit(' ').next());
                let (rows, complete) = versions(&core, c, scope.unwrap());
                if rows.iter().any(|v| v.contains(version)) || !complete {
                    wrong.push(format!("{id} {c}: {row} is in {rows:?}"));
                }
            }
            for row in got.iter().filter(|r| !r.contains([';', '|'])) {
                let (version, scope) = row.split_once(' ').unwrap();
                let (rows, _) = versions(&core, c, scope);
                let there = |v: &String| v.split(" || ").any(|v| v == version);
                if !rows.iter().any(there) || !facts.contains(version) {
                    wrong.push(format!("{id} {c}: {row} is not in {rows:?} or {facts}"));
                }
                let asked = match scope {
                    "dev" | "test" => "dev",
                    _ => "runtime",
                };
                let exact = format!("{c}@=={version}");
                let (verdict, code) = depends(&core, id, &exact, asked);
                if verdict != "supported" {
                    wrong.push(format!("{id} {exact} {scope}: {verdict} {code}"));
                }
            }
        }
        for (via, c, scope, want) in &case.says {
            let (verdict, code) = match *via {
                "direct" => declares(&core, id, c, scope),
                _ => depends(&core, id, c, scope),
            };
            // With the reason where that is asked for.
            if verdict != *want && format!("{verdict} {code}") != *want {
                wrong.push(format!(
                    "{id} {via} {c} {scope}: {verdict} {code}, not {want}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

const OLD: &str = "python_full_version < '3.12'";
const NEW: &str = "python_full_version >= '3.12'";

/// uv: a requirement stands for every version that some Python of the project
/// gets, and each version has a row for every scope that needs it.
#[test]
fn a_version_that_two_scopes_need_has_a_row_for_each() {
    let two = |name: &str| {
        format!(
            "{}, {}",
            uv_need(name, "2.4.6", OLD),
            uv_need(name, "2.5.5", NEW)
        )
    };
    let numpy = uv_entry("numpy", "2.4.6", "") + &uv_entry("numpy", "2.5.5", "");
    let forked = uv_app(
        ">=3.11",
        "",
        &format!(
            "dependencies = [{}]\n\n[package.dev-dependencies]\ndev = [{}]\n",
            uv_need("pandas", "", OLD),
            two("numpy")
        ),
    ) + &uv_entry(
        "pandas",
        "3.0",
        &format!("dependencies = [{}]", two("numpy")),
    ) + &numpy;
    let own = uv_app(
        ">=3.11",
        "",
        &format!(
            "dependencies = [{}]\n\n[package.dev-dependencies]\ndev = [{}]\n",
            uv_need("numpy", "2.4.6", OLD),
            two("numpy")
        ),
    ) + &numpy;
    let same = uv_app(
        ">=3.11",
        "",
        &format!(
            "dependencies = [{}]\n\n[package.dev-dependencies]\ndev = [{}]\n",
            uv_need("pandas", "", ""),
            uv_need("numpy", "", "")
        ),
    ) + &uv_entry(
        "pandas",
        "3.0",
        &format!("dependencies = [{}]", uv_need("numpy", "", "")),
    ) + &uv_entry("numpy", "2.4.6", "");
    // Of cffi one part of the way is for one platform and one for another
    // version of Python.
    let way = uv_app(
        ">=3.11",
        "",
        &format!(
            "dependencies = [{}]\n\n[package.dev-dependencies]\ndev = [{}]\n",
            uv_need("crypto", "", "sys_platform != 'win32'"),
            uv_need("pycparser", "", "")
        ),
    ) + &uv_entry(
        "crypto",
        "1.0",
        &format!(
            "dependencies = [{}]",
            uv_need("cffi", "", "platform_python_implementation != 'PyPy'")
        ),
    ) + &uv_entry(
        "cffi",
        "1.0",
        &format!(
            "dependencies = [{}, {}]",
            uv_need("pycparser", "", "implementation_name != 'PyPy'"),
            uv_need("odd", "", "platform_release >= '6'")
        ),
    ) + &uv_entry("pycparser", "2.0", "")
        + &uv_entry("odd", "1.0", "");
    check_locked(&[
        Locked {
            id: "w/forked",
            files: vec![
                (
                    "pyproject.toml",
                    app(
                        ">=3.11",
                        "\"pandas; python_version < '3.12'\"",
                        "[dependency-groups]\ndev = [\"numpy>=2\"]",
                    ),
                ),
                ("uv.lock", forked),
            ],
            has: vec![("numpy", &["2.4.6 dev", "2.4.6 runtime", "2.5.5 dev"])],
            says: vec![
                ("direct", "pypi:numpy@<2.5", "dev", "unverifiable"),
                ("direct", "pypi:numpy@>=2", "dev", "supported"),
                ("any", "pypi:numpy@<2.5", "dev", "supported"),
                ("any", "pypi:numpy@>=2.5", "dev", "supported"),
                ("any", "pypi:numpy@>=2.5", "runtime", "contradicted"),
                ("any", "pypi:numpy@<2.5", "runtime", "supported"),
            ],
        },
        Locked {
            id: "w/own",
            files: vec![
                (
                    "pyproject.toml",
                    app(
                        ">=3.11",
                        "\"numpy; python_version < '3.12'\"",
                        "[dependency-groups]\ndev = [\"numpy\"]",
                    ),
                ),
                ("uv.lock", own),
            ],
            has: vec![("numpy", &["2.4.6 compile", "2.4.6 dev", "2.5.5 dev"])],
            says: vec![
                ("direct", "pypi:numpy@<2.5", "runtime", "supported"),
                ("direct", "pypi:numpy@>=2.5", "runtime", "contradicted"),
                ("direct", "pypi:numpy@>=2.5", "dev", "unverifiable"),
            ],
        },
        Locked {
            id: "w/same",
            files: vec![
                (
                    "pyproject.toml",
                    app(
                        ">=3.11",
                        "\"pandas\"",
                        "[dependency-groups]\ndev = [\"numpy\"]",
                    ),
                ),
                ("uv.lock", same),
            ],
            has: vec![
                ("numpy", &["2.4.6 dev", "2.4.6 runtime"]),
                ("pandas", &["3.0 compile"]),
            ],
            says: vec![("any", "pypi:numpy@<2", "runtime", "contradicted")],
        },
        Locked {
            id: "w/way",
            files: vec![
                (
                    "pyproject.toml",
                    app(
                        ">=3.11",
                        "\"crypto; sys_platform != 'win32'\"",
                        "[dependency-groups]\ndev = [\"pycparser\"]",
                    ),
                ),
                ("uv.lock", way),
            ],
            has: vec![
                ("pycparser", &["2.0 dev", "2.0 runtime"]),
                // Not decided, and so left where it can be.
                ("odd", &["1.0 runtime"]),
            ],
            says: vec![],
        },
    ]);
}

/// Poetry before 2.0 writes neither groups nor, for an extra, more than that a
/// need is optional.
#[test]
fn an_optional_need_counts_only_with_its_extra() {
    let entry = |name: &str, version: &str, more: &str| {
        format!(
            "[[package]]\nname = \"{name}\"\nversion = \"{version}\"\noptional = false\npython-versions = \"*\"\n\n{more}\n"
        )
    };
    let end = "[metadata]\nlock-version = \"2.0\"\npython-versions = \"^3.11\"\n";
    let project = |main: &str, dev: &str| {
        format!(
            "[tool.poetry]\nname = \"app\"\nversion = \"0\"\n\n[tool.poetry.dependencies]\npython = \"^3.11\"\n{main}\n\n[tool.poetry.group.dev.dependencies]\n{dev}\n"
        )
    };
    let lock = entry("cryptography", "42.0", "")
        + &entry(
            "pygithub",
            "2.0",
            "[package.dependencies]\npyjwt = {version = \">=2\", extras = [\"crypto\"]}\n",
        )
        + &entry(
            "pyjwt",
            "2.8",
            "[package.dependencies]\ncryptography = {version = \">=3\", optional = true, markers = \"extra == \\\"crypto\\\"\"}\nsphinx = {version = \"*\", optional = true, markers = \"extra == \\\"docs\\\"\"}\n\n[package.extras]\ncrypto = [\"cryptography (>=3)\"]\ndocs = [\"sphinx\"]\n",
        )
        + &entry("sphinx", "7.0", "");
    // What a list of entries takes in each environment.
    let list =
        "left = [{version = \"<2\", python = \"<3.12\"}, {version = \">=2\", python = \">=3.12\"}]";
    let both = entry("left", "1.0", "") + &entry("left", "2.0", "");
    let tool = entry("tool", "1.0", "[package.dependencies]\nleft = \"<2\"\n");
    let odd = entry(
        "tool",
        "1.0",
        "[package.dependencies]\nleft = \"*\"\nodd = \"*\"\n",
    ) + &entry("odd", "1.0", "")
        + &entry("odd", "2.0", "[package.dependencies]\nleft = \"<2\"\n");
    check_locked(&[
        Locked {
            id: "x/dev",
            files: vec![
                (
                    "pyproject.toml",
                    project("pyjwt = \"*\"", "PyGithub = \"*\"\ncryptography = \"*\""),
                ),
                ("poetry.lock", lock.clone() + end),
            ],
            has: vec![
                ("cryptography", &["42.0 dev"]),
                ("pyjwt", &["2.8 compile", "2.8 dev"]),
                // No extra that is asked for needs it.
                ("sphinx", &["7.0; not installed dev"]),
            ],
            says: vec![
                ("any", "pypi:cryptography", "runtime", "unverifiable"),
                ("any", "pypi:sphinx", "dev", "unverifiable"),
                ("any", "pypi:sphinx@>=7", "all", "unverifiable"),
            ],
        },
        Locked {
            id: "x/along",
            files: vec![
                (
                    "pyproject.toml",
                    project("pyjwt = \"*\"", "PyGithub = \"*\""),
                ),
                ("poetry.lock", lock.clone() + end),
            ],
            has: vec![("cryptography", &["42.0 dev"])],
            says: vec![("any", "pypi:cryptography", "runtime", "unverifiable")],
        },
        Locked {
            id: "x/asked",
            files: vec![
                (
                    "pyproject.toml",
                    project(
                        "pyjwt = {version = \"*\", extras = [\"crypto\"]}",
                        "cryptography = \"*\"",
                    ),
                ),
                ("poetry.lock", lock + end),
            ],
            has: vec![("cryptography", &["42.0 dev", "42.0 runtime"])],
            says: vec![],
        },
        Locked {
            id: "x/list",
            files: vec![
                (
                    "pyproject.toml",
                    project(list, "tool = {version = \"*\", python = \"<3.12\"}"),
                ),
                ("poetry.lock", both.clone() + &tool + end),
            ],
            has: vec![("left", &["1.0 compile", "1.0 dev", "2.0 compile"])],
            says: vec![],
        },
        Locked {
            // The lockfile has it for the group only, and is older than what
            // the project asks for.
            id: "x/moved",
            files: vec![
                ("pyproject.toml", project("left = \">=2\"", "")),
                (
                    "poetry.lock",
                    both.replace("optional = false", "groups = [\"dev\"]")
                        + &end.replace("2.0", "2.1"),
                ),
            ],
            // One that goes by the groups does not install it for the project.
            has: vec![(
                "left",
                &["1.0 dev", "2.0 dev", "2.0; Poetry version decides compile"],
            )],
            says: vec![
                ("direct", "pypi:left@>=2", "runtime", "unverifiable"),
                ("direct", "pypi:left@<2", "runtime", "contradicted"),
            ],
        },
        Locked {
            // Of the two one version of each goes with an older one of the
            // other, and the lockfile does not say which is there.
            id: "x/open",
            files: vec![
                ("pyproject.toml", project("tool = \"*\"", "")),
                ("poetry.lock", both.clone() + &odd + end),
            ],
            has: vec![("tool", &["1.0 compile"])],
            says: vec![
                ("any", "pypi:left", "runtime", "unverifiable"),
                ("any", "pypi:left@>=1", "runtime", "unverifiable"),
                ("any", "pypi:left@<2", "runtime", "unverifiable"),
                ("any", "pypi:left@>=3", "runtime", "unverifiable"),
            ],
        },
        Locked {
            // The same where a group asks for it too.
            id: "x/open-dev",
            files: vec![
                ("pyproject.toml", project("tool = \"*\"", "left = \"<2\"")),
                ("poetry.lock", both.clone() + &odd + end),
            ],
            has: vec![],
            says: vec![
                ("any", "pypi:left@>=1", "runtime", "unverifiable"),
                ("any", "pypi:left@<2", "dev", "supported"),
            ],
        },
        Locked {
            // Poetry takes the highest that everything there admits, and
            // without the group nothing asks for the lower one. With it the
            // project gets that too.
            id: "x/highest",
            files: vec![
                (
                    "pyproject.toml",
                    project(
                        "left = \"*\"",
                        "tool = {version = \"*\", python = \"<3.12\"}",
                    ),
                ),
                ("poetry.lock", both + &tool + end),
            ],
            has: vec![("left", &["1.0 dev", "1.0; or none compile", "2.0 compile"])],
            says: vec![],
        },
    ]);
}

/// uv writes into the markers which of the extras and groups in conflict is
/// there.
#[test]
fn groups_in_conflict_are_not_there_at_run_time() {
    let one = "extra == 'group-3-app-old'";
    let two = "extra == 'group-3-app-new' or extra != 'group-3-app-old'";
    let lock = uv_app(
        ">=3.11",
        "conflicts = [[\n    { package = \"app\", group = \"new\" },\n    { package = \"app\", group = \"old\" },\n]]\n",
        &format!(
            "dependencies = [{}]\n\n[package.dev-dependencies]\nnew = [{}]\nold = [{}]\n",
            uv_need("pandas", "", ""),
            uv_need("numpy", "2.0", ""),
            uv_need("numpy", "1.0", "")
        ),
    ) + &uv_entry(
        "pandas",
        "3.0",
        &format!(
            "dependencies = [{}, {}, {}, {}]",
            uv_need("numpy", "1.0", one),
            uv_need("numpy", "2.0", two),
            uv_need("compat", "", one),
            uv_need(
                "never",
                "",
                &format!("{one} and extra == 'group-3-app-new'")
            )
        ),
    ) + &uv_entry("numpy", "1.0", "")
        + &uv_entry("numpy", "2.0", "")
        + &uv_entry("compat", "1.0", "")
        + &uv_entry("never", "1.0", "");
    let extra = lock
        .replace("group-3-app", "extra-3-app")
        .replace("group = ", "extra = ")
        .replace("dev-dependencies", "optional-dependencies");
    let lists = "old = [\"numpy<2\"]\nnew = [\"numpy>=2\"]\n";
    let project = |table: &str| app(">=3.11", "\"pandas\"", &format!("[{table}]\n{lists}"));
    check_locked(&[
        Locked {
            id: "y/groups",
            files: vec![
                ("pyproject.toml", project("dependency-groups")),
                ("uv.lock", lock),
            ],
            has: vec![
                ("numpy", &["1.0 dev", "2.0 dev", "2.0 runtime"]),
                // Beside the older group the project needs it.
                ("compat", &["1.0 dev"]),
                ("never", &["1.0; not installed dev"]),
            ],
            says: vec![
                ("any", "pypi:numpy@<2", "runtime", "contradicted"),
                ("any", "pypi:numpy@<2", "dev", "supported"),
            ],
        },
        Locked {
            id: "y/extras",
            files: vec![
                ("pyproject.toml", project("project.optional-dependencies")),
                ("uv.lock", extra),
            ],
            has: vec![("numpy", &["1.0 optional", "2.0 optional", "2.0 runtime"])],
            says: vec![],
        },
    ]);
}

/// The extra of a package is followed as `uv.lock` lists it.
#[test]
fn what_the_extra_of_a_package_needs_comes_along() {
    let of = |extras: &str| {
        let need = format!("{{ name = \"uvicorn\"{extras} }}");
        uv_app(
            ">=3.11",
            "",
            &format!(
                "dependencies = [{need}]\n\n[package.dev-dependencies]\ndev = [{need}, {{ name = \"uvicorn\", extra = [\"standard\"] }}]\n"
            ),
        ) + &uv_entry(
            "uvicorn",
            "0.30",
            &format!(
                "dependencies = [{}]\n\n[package.optional-dependencies]\nstandard = [{}, {}]\n",
                uv_need("click", "", ""),
                uv_need("httptools", "", ""),
                uv_need("uvloop", "", "sys_platform != 'win32'"),
            ),
        ) + &uv_entry("click", "8.0", "")
            + &uv_entry("httptools", "0.6", "")
            + &uv_entry("uvloop", "0.20", "")
    };
    let project = |spec: &str| {
        app(
            ">=3.11",
            &format!("\"{spec}\""),
            "[dependency-groups]\ndev = [\"uvicorn[standard]\"]",
        )
    };
    check_locked(&[
        Locked {
            id: "z/asked",
            files: vec![
                ("pyproject.toml", project("uvicorn[standard]")),
                ("uv.lock", of(", extra = [\"standard\"]")),
            ],
            has: vec![
                ("httptools", &["0.6 dev", "0.6 runtime"]),
                ("uvloop", &["0.20 dev", "0.20 runtime"]),
                ("click", &["8.0 dev", "8.0 runtime"]),
            ],
            says: vec![],
        },
        Locked {
            id: "z/bare",
            files: vec![("pyproject.toml", project("uvicorn")), ("uv.lock", of(""))],
            has: vec![
                ("httptools", &["0.6 dev"]),
                ("click", &["8.0 dev", "8.0 runtime"]),
            ],
            says: vec![],
        },
    ]);
}

/// What a lockfile has for versions of Python that the project skips is not
/// installed, and a build requirement is not what is locked.
#[test]
fn a_skipped_python_and_a_build_have_nothing_of_the_lockfile() {
    let gap = "python_full_version == '3.10.*'";
    let not = "python_full_version != '3.10.*'";
    let lock = uv_app(
        ">=3.9, !=3.10.*",
        "",
        &format!("dependencies = [{}]\n", uv_need("tool", "", "")),
    ) + &uv_entry(
        "tool",
        "1.0",
        &format!(
            "dependencies = [{}, {}]",
            uv_need("left", "1.0", gap),
            uv_need("left", "2.0", not)
        ),
    ) + &uv_entry("left", "1.0", "")
        + &uv_entry("left", "2.0", "");
    let build = "[build-system]\nrequires = [\"left>=3\"]\nbuild-backend = \"left\"\n";
    let web = lock.replacen(
        "dependencies = [",
        "[package.optional-dependencies]\nweb = [",
        1,
    );
    // The project is for one platform only.
    let limited = lock.replace(
        "!=3.10.*\"\n",
        "!=3.10.*\"\nsupported-markers = [\n    \"sys_platform == 'linux'\",\n]\n",
    );
    let limited = limited.replace(gap, "sys_platform == 'win32'");
    check_locked(&[
        Locked {
            id: "zz/gap",
            files: vec![
                ("pyproject.toml", app(">=3.9,!=3.10.*", "\"tool\"", "")),
                ("uv.lock", lock.clone()),
            ],
            has: vec![("left", &["1.0; not installed dev", "2.0 runtime"])],
            says: vec![
                ("any", "pypi:left@<2", "all", "unverifiable"),
                ("any", "pypi:left@>=2", "all", "supported"),
            ],
        },
        Locked {
            id: "zz/declared",
            files: vec![
                (
                    "pyproject.toml",
                    app(">=3.9,!=3.10.*", "\"tool\", \"left\"", ""),
                ),
                (
                    "uv.lock",
                    lock.replace(
                        "dependencies = [{ name = \"tool\" }]",
                        &format!(
                            "dependencies = [{{ name = \"tool\" }}, {}, {}]",
                            uv_need("left", "1.0", gap),
                            uv_need("left", "2.0", not)
                        ),
                    ),
                ),
            ],
            has: vec![("left", &["1.0; not installed dev", "2.0 compile"])],
            says: vec![("any", "pypi:left@<2", "all", "contradicted")],
        },
        Locked {
            // Only an extra needs it, and that is not for the development.
            id: "zz/extra",
            files: vec![
                (
                    "pyproject.toml",
                    app(
                        ">=3.9,!=3.10.*",
                        "",
                        "[project.optional-dependencies]\nweb = [\"tool\"]",
                    ),
                ),
                ("uv.lock", web.clone()),
            ],
            has: vec![("left", &["1.0; not installed dev", "2.0 optional"])],
            says: vec![
                ("any", "pypi:left", "dev", "unverifiable"),
                ("any", "pypi:left", "runtime", "supported"),
            ],
        },
        Locked {
            id: "zz/both",
            files: vec![
                (
                    "pyproject.toml",
                    app(
                        ">=3.9,!=3.10.*",
                        "",
                        "[project.optional-dependencies]\nweb = [\"tool\", \"left\"]",
                    ),
                ),
                (
                    "uv.lock",
                    web.replace(
                        "web = [{ name = \"tool\" }]",
                        &format!(
                            "web = [{{ name = \"tool\" }}, {}, {}]",
                            uv_need("left", "1.0", gap),
                            uv_need("left", "2.0", not)
                        ),
                    ),
                ),
            ],
            has: vec![("left", &["1.0; not installed dev", "2.0 optional"])],
            says: vec![
                ("any", "pypi:left", "dev", "unverifiable"),
                ("any", "pypi:left@>=2", "dev", "unverifiable"),
                ("any", "pypi:left", "runtime", "supported"),
            ],
        },
        Locked {
            id: "zz/limited",
            files: vec![
                (
                    "pyproject.toml",
                    app(
                        ">=3.9,!=3.10.*",
                        "\"tool\"",
                        "[tool.uv]\nenvironments = [\"sys_platform == 'linux'\"]",
                    ),
                ),
                ("uv.lock", limited),
            ],
            has: vec![("left", &["1.0; not installed dev", "2.0 runtime"])],
            says: vec![],
        },
        Locked {
            id: "zz/build",
            files: vec![
                ("pyproject.toml", app(">=3.9,!=3.10.*", "\"tool\"", build)),
                ("uv.lock", lock),
            ],
            has: vec![],
            says: vec![
                ("direct", "pypi:left@>=3", "all", "supported"),
                ("direct", "pypi:left@<3", "all", "contradicted"),
                ("direct", "pypi:left@==2.0", "all", "contradicted"),
                ("any", "pypi:left@==2.0", "all", "supported"),
            ],
        },
    ]);
}

/// An entry of a `poetry.lock` without groups.
fn poetry_entry(name: &str, version: &str, more: &str) -> String {
    format!(
        "[[package]]\nname = \"{name}\"\nversion = \"{version}\"\noptional = false\npython-versions = \"*\"\n\n{more}\n"
    )
}

/// The project `app` of Poetry with its packages, and the tables after them.
fn poetry_app(main: &str, more: &str) -> String {
    format!(
        "[tool.poetry]\nname = \"app\"\nversion = \"0\"\n\n[tool.poetry.dependencies]\npython = \"^3.11\"\n{main}\n\n{more}\n"
    )
}

const POETRY_END: &str = "[metadata]\nlock-version = \"2.0\"\npython-versions = \"^3.11\"\n";

/// What a marker compares whose values cannot be listed can end either way, and
/// each version is there for one of the two.
#[test]
fn a_marker_on_a_release_leaves_both_versions() {
    let both = |name: &str| poetry_entry(name, "2.10", "") + &poetry_entry(name, "3.4", "");
    // `idna` with two bounds, each under its own marker.
    let list = |old: &str, new: &str, more: &str| {
        format!(
            "idna = [{{version = \"<3\", markers = \"{old}\"{more}}}, {{version = \">=3\", markers = \"{new}\"{more}}}]"
        )
    };
    let pairs = [
        (
            "release",
            "platform_release < '20'",
            "platform_release >= '20'",
        ),
        // Beside another one the higher version is not said.
        (
            "beside",
            "platform_release < '20'",
            "platform_release >= '6'",
        ),
        (
            "same",
            "platform_release != '6.8'",
            "platform_release == '6.8'",
        ),
        (
            "part",
            "'azure' in platform_release",
            "'azure' not in platform_release",
        ),
        (
            "version",
            "platform_version == '1'",
            "platform_version != '1'",
        ),
        (
            "full",
            "python_full_version < '3.12.4'",
            "python_full_version >= '3.12.4'",
        ),
        (
            "implementation",
            "implementation_version == '3.12.4'",
            "implementation_version != '3.12.4'",
        ),
        (
            "with",
            "platform_release < '20' and sys_platform == 'win32'",
            "platform_release >= '20' or sys_platform != 'win32'",
        ),
    ];
    let mut cases: Vec<(String, String, String, &[&str])> = Vec::new();
    for (id, old, new) in pairs {
        if id != "beside" {
            let main = list(old, new, "");
            let files = (poetry_app(&main, ""), both("idna") + POETRY_END);
            cases.push((
                format!("r/{id}"),
                files.0,
                files.1,
                &["2.10 compile", "3.4 compile"],
            ));
        }
        // The same for an extra of the project.
        if matches!(id, "release" | "full") {
            let main = list(old, new, ", optional = true");
            let extra = "[tool.poetry.extras]\nnames = [\"idna\"]\n";
            let lock = both("idna").replace("optional = false", "optional = true")
                + "[extras]\nnames = [\"idna\"]\n\n"
                + POETRY_END;
            let app = poetry_app(&main, extra);
            cases.push((
                format!("r/extra-{id}"),
                app,
                lock,
                &["2.10 optional", "3.4 optional"],
            ));
        }
        // And for a package that needs one of them, beside one that needs any.
        let needs = format!(
            "[package.dependencies]\nidna = {{version = \"<3\", markers = \"{}\"}}\n",
            old.replace('\'', "\\\"")
        );
        let lock = both("idna")
            + &poetry_entry("tool", "1.0", &needs)
            + &poetry_entry("web", "1.0", "[package.dependencies]\nidna = \"*\"\n")
            + POETRY_END;
        let app = poetry_app("tool = \"*\"\nweb = \"*\"", "");
        cases.push((
            format!("r/along-{id}"),
            app,
            lock,
            &["2.10 runtime", "3.4 runtime"],
        ));
    }
    let says = [
        ("any", "pypi:idna@<3", "runtime", "supported"),
        ("any", "pypi:idna@>=3", "runtime", "supported"),
        ("any", "pypi:idna@>=4", "runtime", "contradicted"),
    ];
    let mut all: Vec<Locked<'_>> = cases
        .iter()
        .map(|(id, app, lock, want)| Locked {
            id,
            files: vec![
                ("pyproject.toml", app.clone()),
                ("poetry.lock", lock.clone()),
            ],
            has: vec![("idna", *want)],
            // Of a package that is only needed by another one the answer for a
            // version that the lockfile does not have is another one.
            says: says[..if id.contains("along") { 2 } else { 3 }].to_vec(),
        })
        .collect();
    // One that is not understood says nothing of which version is there.
    let odd = list(
        "python_version in '3.11 3.12'",
        "python_version not in '3.11 3.12'",
        "",
    );
    all.push(Locked {
        id: "r/odd",
        files: vec![
            ("pyproject.toml", poetry_app(&odd, "")),
            ("poetry.lock", both("idna") + POETRY_END),
        ],
        has: vec![("idna", &["2.10 || 3.4 compile", "2.10 || 3.4 compile"])],
        says: vec![
            ("any", "pypi:idna@<3", "runtime", "unverifiable"),
            ("any", "pypi:idna@>=3", "runtime", "unverifiable"),
            ("any", "pypi:idna@>=4", "runtime", "contradicted"),
        ],
    });
    // Poetry has no order for these: the marker is met nowhere.
    let order = |name: &str| {
        let need = format!(
            "[package.dependencies]\nleft = {{version = \"*\", markers = \"{name} >= \\\"1\\\"\"}}\n"
        );
        poetry_entry("tool", "1.0", &need) + &poetry_entry("left", "1.0", "") + POETRY_END
    };
    for (id, name) in [
        ("r/order-version", "platform_version"),
        ("r/order-implementation", "implementation_version"),
    ] {
        all.push(Locked {
            id,
            files: vec![
                ("pyproject.toml", poetry_app("tool = \"*\"", "")),
                ("poetry.lock", order(name)),
            ],
            has: vec![("left", &["1.0; not installed dev"])],
            says: vec![("any", "pypi:left@>=1", "runtime", "unverifiable")],
        });
    }
    // A release has one for it: that of versions.
    let release =
        |marker: &str| order("platform_release").replace("platform_release >= \\\"1\\\"", marker);
    let there: &[&str] = &["1.0 runtime"];
    let not: &[&str] = &["1.0; not installed dev"];
    for (id, marker, want) in [
        (
            "r/release-order",
            "platform_release >= '6' and platform_release < '20'",
            there,
        ),
        (
            "r/release-between",
            "platform_release > '6' and platform_release < '7'",
            there,
        ),
        (
            "r/release-same",
            "platform_release >= '6.0' and platform_release <= '6'",
            there,
        ),
        (
            "r/release-never",
            "platform_release >= '6' and platform_release < '6'",
            not,
        ),
    ] {
        all.push(Locked {
            id,
            files: vec![
                ("pyproject.toml", poetry_app("tool = \"*\"", "")),
                ("poetry.lock", release(marker)),
            ],
            has: vec![("left", want)],
            says: vec![],
        });
    }
    // uv has: it compares texts, but from 0.12.16 on releases of macOS as
    // versions, and the version of CPython is that of Python.
    let by_uv: &[&str] = &["1.0; uv version decides runtime"];
    let uv = |marker: &str| {
        uv_app(
            ">=3.11",
            "",
            &format!("dependencies = [{}]\n", uv_need("tool", "", "")),
        ) + &uv_entry(
            "tool",
            "1.0",
            &format!("dependencies = [{}]", uv_need("left", "", marker)),
        ) + &uv_entry("left", "1.0", "")
    };
    for (id, marker, want) in [
        ("r/uv-version", "platform_version >= '10'", there),
        (
            "r/uv-text",
            "platform_release >= '6' and platform_release < '60'",
            there,
        ),
        (
            "r/uv-order",
            "platform_release >= '6' and platform_release < '20'",
            by_uv,
        ),
        (
            "r/uv-same",
            "platform_release == '6' and platform_release == '7'",
            not,
        ),
        (
            "r/uv-implementation",
            "implementation_version >= '3.12.4'",
            there,
        ),
        (
            "r/uv-implementations",
            "implementation_version >= '3.12.4' and python_version < '3.12' and implementation_name == 'cpython'",
            not,
        ),
    ] {
        all.push(Locked {
            id,
            files: vec![
                ("pyproject.toml", app(">=3.11", "\"tool\"", "")),
                ("uv.lock", uv(marker)),
            ],
            has: vec![("left", want)],
            says: vec![],
        });
    }
    check_locked(&all);
}

/// For a `poetry.lock` without groups the packages that are installed along
/// decide which version of another one is there. Optional ones that nobody asked
/// for count too, but where their marker names the extra: Poetry 1 counts those
/// and Poetry 2 does not.
#[test]
fn a_version_that_depends_on_what_else_is_installed_is_not_certain() {
    let left = "left = {version = \"*\", markers = \"sys_platform == 'win32'\"}";
    let both = poetry_entry("left", "1.0", "") + &poetry_entry("left", "2.0", "");
    let tool = poetry_entry("tool", "1.0", "[package.dependencies]\nleft = \"<2\"\n");
    let dev = "[tool.poetry.group.dev.dependencies]\n";
    let new = "left = {version = \">=2\", markers = \"sys_platform != 'win32'\"}\n";
    let optional = |marker: &str| {
        let main =
            format!("{left}\ntool = {{version = \"*\", optional = true, markers = \"{marker}\"}}");
        let more = format!("[tool.poetry.extras]\nx = [\"tool\"]\n\n{dev}{new}");
        let lock = both.clone()
            + &tool.replace("optional = false", "optional = true")
            + "[extras]\nx = [\"tool\"]\n\n"
            + POETRY_END;
        vec![
            ("pyproject.toml", poetry_app(&main, &more)),
            ("poetry.lock", lock),
        ]
    };
    check_locked(&[
        Locked {
            // Only `tool`, which is not asked for, does not take 2.0. No
            // Poetry installs that here all the same.
            id: "o/optional",
            files: optional("sys_platform == 'win32'"),
            has: vec![
                ("left", &["1.0 compile", "1.0 optional", "2.0 dev"]),
                ("tool", &["1.0 optional"]),
            ],
            says: vec![
                ("any", "pypi:left@<2", "runtime", "supported"),
                ("any", "pypi:left@>=2", "runtime", "contradicted"),
                ("any", "pypi:left@>=2", "dev", "supported"),
            ],
        },
        Locked {
            // Where the marker names the extra Poetry 2 does.
            id: "o/marked",
            files: optional("sys_platform == 'win32' and extra == 'x'"),
            has: vec![(
                "left",
                &[
                    "1.0 optional",
                    "1.0 || 2.0 compile",
                    "1.0 || 2.0 compile",
                    "2.0 dev",
                ],
            )],
            says: vec![
                ("any", "pypi:left@<3", "runtime", "supported"),
                ("any", "pypi:left@>=2", "runtime", "unverifiable"),
                ("any", "pypi:left@>=3", "runtime", "contradicted"),
                ("any", "pypi:left@>=2", "dev", "supported"),
            ],
        },
        Locked {
            // What the project asks for on no platform is there for the group.
            id: "o/other-scope",
            files: vec![
                (
                    "pyproject.toml",
                    poetry_app(
                        "left = {version = \"*\", markers = \"sys_platform == 'win32' and sys_platform == 'linux'\"}",
                        &format!("{dev}left = \"*\"\n"),
                    ),
                ),
                ("poetry.lock", poetry_entry("left", "1.0", "") + POETRY_END),
            ],
            has: vec![("left", &["1.0 dev"])],
            says: vec![
                ("any", "pypi:left@>=1", "runtime", "unverifiable"),
                ("any", "pypi:left@>=1", "dev", "supported"),
            ],
        },
        Locked {
            // Nor is an optional one that no extra has, beside the tests.
            id: "o/lone-and-test",
            files: vec![
                (
                    "pyproject.toml",
                    poetry_app(
                        "left = {version = \"*\", optional = true}",
                        "[tool.poetry.group.test.dependencies]\nleft = \"==1.0\"\n",
                    ),
                ),
                ("poetry.lock", poetry_entry("left", "1.0", "") + POETRY_END),
            ],
            has: vec![("left", &["1.0 test"])],
            says: vec![
                ("any", "pypi:left@==1.0", "runtime", "unverifiable"),
                ("any", "pypi:left@==1.0", "dev", "supported"),
                ("any", "pypi:left@<1", "runtime", "contradicted"),
            ],
        },
        Locked {
            // A list of requirements for the tests says no more of the scopes
            // than its own lines.
            id: "o/list",
            files: vec![
                ("pyproject.toml", app(">=3.11", "\"left>=1\"", "")),
                (
                    "requirements-test.txt",
                    "left==1.5\n    # via tool\ntool==1.0\n    # via -r test.in\n".into(),
                ),
            ],
            has: vec![],
            says: vec![("any", "pypi:left@==1.5", "runtime", "supported")],
        },
        Locked {
            // With the group, which is there when nothing else is said, the
            // project gets 1.0, and 2.0 without it.
            id: "o/group",
            files: vec![
                (
                    "pyproject.toml",
                    poetry_app(
                        "left = \"*\"",
                        &format!(
                            "{dev}tool = {{version = \"*\", markers = \"sys_platform == 'win32'\"}}\n"
                        ),
                    ),
                ),
                ("poetry.lock", both.clone() + &tool + POETRY_END),
            ],
            has: vec![("left", &["1.0 dev", "1.0; or none compile", "2.0 compile"])],
            says: vec![
                ("any", "pypi:left@>=2", "runtime", "supported"),
                ("any", "pypi:left@<2", "runtime", "unverifiable fact_maybe"),
                ("any", "pypi:left@<2", "dev", "supported"),
                ("any", "pypi:left@<1", "runtime", "contradicted"),
                ("any", "pypi:left@>=3", "runtime", "contradicted"),
            ],
        },
        Locked {
            // `optional` of an entry does not count where the project needs it.
            id: "o/said-optional",
            files: vec![
                (
                    "pyproject.toml",
                    poetry_app(
                        "web = \"*\"\nleft = {version = \"*\", optional = true}",
                        "[tool.poetry.extras]\nx = [\"left\"]\n",
                    ),
                ),
                (
                    "poetry.lock",
                    poetry_entry("left", "1.0", "").replace("optional = false", "optional = true")
                        + &poetry_entry("web", "1.0", "[package.dependencies]\nleft = \"*\"\n")
                        + "[extras]\nx = [\"left\"]\n\n"
                        + POETRY_END,
                ),
            ],
            has: vec![("left", &["1.0 optional", "1.0 runtime"])],
            says: vec![],
        },
    ]);
}

/// An optional package that no extra of the project has cannot be asked for.
/// Poetry installs it nevertheless for a lockfile that has the groups, from
/// version 2 on.
#[test]
fn an_optional_package_without_an_extra_depends_on_poetry() {
    let main = "web = \"*\"\nsolo = {version = \"*\", optional = true}";
    let optional = |name: &str, more: &str| {
        poetry_entry(name, "1.0", more).replace("optional = false", "optional = true")
    };
    let old = poetry_entry("web", "1.0", "")
        + &optional("solo", "[package.dependencies]\nleft = \"*\"\n")
        + &optional("left", "")
        + POETRY_END;
    let new = old
        .replace("optional = true", "optional = true\ngroups = [\"main\"]")
        .replace("optional = false", "optional = false\ngroups = [\"main\"]")
        .replace("lock-version = \"2.0\"", "lock-version = \"2.1\"");
    // Of an extra: the entry has its marker.
    let extra = new
        .replace(
            "optional = true\n",
            "optional = true\nmarkers = \"extra == \\\"x\\\"\"\n",
        )
        .replace("[metadata]", "[extras]\nx = [\"solo\"]\n\n[metadata]");
    let files =
        |app: String, lock: &str| vec![("pyproject.toml", app), ("poetry.lock", lock.to_string())];
    let app = poetry_app(main, "");
    let with = poetry_app(main, "[tool.poetry.extras]\nx = [\"solo\"]\n");
    check_locked(&[
        Locked {
            id: "p/old",
            files: files(app.clone(), &old),
            has: vec![
                ("solo", &["1.0; not installed optional"]),
                ("left", &["1.0; not installed optional"]),
                ("web", &["1.0 compile"]),
            ],
            says: vec![
                ("any", "pypi:solo@>=1", "runtime", "unverifiable"),
                ("any", "pypi:solo@<1", "runtime", "contradicted"),
                ("any", "pypi:left@>=1", "runtime", "unverifiable"),
            ],
        },
        Locked {
            id: "p/new",
            files: files(app, &new),
            has: vec![
                ("solo", &["1.0; Poetry version decides runtime"]),
                ("left", &["1.0; Poetry version decides runtime"]),
                ("web", &["1.0 compile"]),
            ],
            says: vec![
                ("any", "pypi:solo@>=1", "runtime", "unverifiable"),
                ("any", "pypi:solo@<1", "runtime", "contradicted"),
                ("any", "pypi:left@>=1", "runtime", "unverifiable"),
            ],
        },
        Locked {
            id: "p/extra",
            files: files(with, &extra),
            has: vec![
                ("solo", &["1.0 optional"]),
                ("left", &["1.0 optional"]),
                ("web", &["1.0 compile"]),
            ],
            says: vec![("any", "pypi:solo@>=1", "runtime", "supported")],
        },
    ]);
}

/// Poetry 1.8 goes from an extra by the names of packages, and Poetry 2 where
/// the markers on the way are met. What one of them installs is not certain, for
/// the rows, the claims and the declaration.
#[test]
fn the_markers_on_the_way_of_an_extra_depend_on_poetry() {
    let on = |name: &str, platform: &str| {
        format!("{name} = {{version = \"*\", markers = \"sys_platform == '{platform}'\"}}\n")
    };
    let optional = |name: &str, needs: &str| {
        poetry_entry(name, "1.0", &format!("[package.dependencies]\n{needs}"))
            .replace("optional = false", "optional = true")
    };
    // `b` has `mid` on each platform, and `a`, which is of the extra, on Windows.
    let lock = |left_on: &str, more: &str| {
        optional("a", &on("mid", "win32"))
            + &optional("b", "mid = \"*\"\n")
            + &optional("left", "")
            + &optional("mid", &on("left", left_on))
            + more
            + "[extras]\nx = [\"a\"]\n\n"
            + POETRY_END
    };
    let main = "a = {version = \"*\", optional = true}\nb = {version = \"*\", optional = true}";
    let extra = "[tool.poetry.extras]\nx = [\"a\"]\n";
    let app = poetry_app(main, extra);
    let itself = format!("{main}\nleft = {{version = \"*\", optional = true}}");
    let itself = poetry_app(&itself, extra);
    let files =
        |app: &str, lock: String| vec![("pyproject.toml", app.to_string()), ("poetry.lock", lock)];
    let by: &[&str] = &["1.0; Poetry version decides optional"];
    let open = vec![
        ("any", "pypi:left@==1.0", "all", "unverifiable"),
        ("any", "pypi:left@==1.0", "runtime", "unverifiable"),
        ("any", "pypi:mid@==1.0", "runtime", "supported"),
        ("any", "pypi:left@>=2", "runtime", "contradicted"),
        ("direct", "pypi:left@==1.0", "runtime", "unverifiable"),
    ];
    let two = poetry_entry("two", "1.0", "") + &poetry_entry("two", "2.0", "");
    check_locked(&[
        Locked {
            id: "w/apart",
            files: files(&app, lock("linux", "")),
            has: vec![("left", by), ("mid", &["1.0 optional"])],
            says: open[..3].to_vec(),
        },
        // Several versions of something else change nothing.
        Locked {
            id: "w/two",
            files: files(&app, lock("linux", &two)),
            has: vec![("left", by), ("mid", &["1.0 optional"])],
            says: open[..3].to_vec(),
        },
        // The project names it as well, and no extra has it.
        Locked {
            id: "w/named",
            files: files(&itself, lock("linux", "")),
            has: vec![("left", by)],
            says: open,
        },
        Locked {
            id: "w/together",
            files: files(&itself, lock("win32", "")),
            has: vec![("left", &["1.0 optional"])],
            says: vec![
                ("any", "pypi:left@==1.0", "runtime", "supported"),
                ("direct", "pypi:left@==1.0", "runtime", "supported"),
            ],
        },
    ]);
}

/// Whether one of its scopes has a version can depend on Poetry. When another
/// scope has that version for certain and no row names another one, the claim that
/// every build has it is supported, and the one about the scope stays open.
#[test]
fn an_open_scope_leaves_the_version_of_every_build_certain() {
    let dir = fixture_dir();
    // `dask` names an extra of its own, which Poetry from 2.1 on follows.
    let dask = poetry_entry(
        "dask",
        "1.0",
        "[package.dependencies]\nleft = {version = \"*\", optional = true}\n[package.extras]\nall = [\"dask[array]\"]\narray = [\"left\"]\n",
    );
    let left = poetry_entry("left", "1.0", "");
    let main = "dask = {version = \"*\", extras = [\"all\"]}";
    let dev = |of: &str| format!("[tool.poetry.group.dev.dependencies]\nleft = {of}\n");
    let app = |id: &str, more: &str, lock: String| {
        let files = [
            ("pyproject.toml", poetry_app(main, more)),
            ("poetry.lock", lock + POETRY_END),
        ];
        let files: Vec<_> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
        repo(&dir, id, &files)
    };
    let two = dask.clone() + &left + &poetry_entry("left", "2.0", "");
    let dask_and_left = dask.clone() + &left;
    let app_of_uv = |deps: &str| self::app(">=3.11", deps, "[dependency-groups]\ndev = [\"left\"]");
    let mut made = vec![
        app("v/beside", &dev("\"*\""), dask.clone() + &left),
        app("v/alone", "", dask.clone() + &left),
        app("v/two", &dev("\"<2\""), two),
        app("v/url", &dev("\"*\""), {
            let source =
                "[package.source]\ntype = \"url\"\nurl = \"https://h.invalid/left-1.0.tar.gz\"\n";
            dask + &poetry_entry("left", "1.0", source)
        }),
    ];
    // What versions of uv differ in is as it was.
    let marker = "platform_release >= '9' and platform_release < '20'";
    let own = format!(
        "dependencies = [{}]\n[package.dev-dependencies]\ndev = [{}]\n",
        uv_need("left", "", marker),
        uv_need("left", "", "")
    );
    let lock = uv_app(">=3.11", "", &own) + &uv_entry("left", "1.0", "");
    let project = app_of_uv(&format!("\"left; {marker}\""));
    made.push(repo(
        &dir,
        "v/uv",
        &[("pyproject.toml", &project), ("uv.lock", &lock)],
    ));
    // Nor is it said of a module that is not read in full.
    let part = poetry_app(main, &dev("\"*\""))
        + "[project]\nname = \"app\"\ndynamic = [\"dependencies\"]\n";
    let lock = dask_and_left + POETRY_END;
    made.push(repo(
        &dir,
        "v/part",
        &[
            ("pyproject.toml", &part),
            ("poetry.lock", &lock),
            (
                "setup.py",
                "from setuptools import setup\nsetup(install_requires=read())\n",
            ),
        ],
    ));
    let f = build(&dir, made);
    let check = |id: &str, rows: &[&str], says: &[(&str, &str)], scopes: [&str; 2]| {
        let core = core_on(&f, &f.graph, &[id], Arm::Full);
        assert_eq!(locked(&core, "pypi:left"), rows, "{id}");
        for (range, want) in says {
            let (verdict, why) = in_range(&core, id, "pypi:left", range, json!({}));
            assert_eq!(verdict, *want, "{id} {range}: {why}");
        }
        for (scope, want) in ["runtime", "dev"].iter().zip(scopes) {
            let (verdict, code) = depends(&core, id, "pypi:left@==1.0", scope);
            assert_eq!(verdict, want, "{id} {scope}: {code}");
        }
    };
    let by = "1.0; Poetry version decides runtime";
    let (yes, open, no) = ("supported", "unverifiable", "contradicted");
    let one = [("==1.0", yes), (">=1", yes), ("==2.0", no)];
    check("v/beside", &["1.0 dev", by], &one, [open, yes]);
    // Without a row that is certain nothing says that there is a build of it.
    let alone = [("==1.0", open), (">=1", open)];
    check("v/alone", &[by], &alone, [open, open]);
    // A row that names another version, or a place, keeps it open.
    let core = core_on(&f, &f.graph, &["v/two"], Arm::Full);
    let rows = locked(&core, "pypi:left");
    assert!(rows.contains(&"1.0 dev".to_string()), "{rows:?}");
    assert!(rows.iter().any(|r| r.starts_with("2.0; ")), "{rows:?}");
    let (verdict, why) = in_range(&core, "v/two", "pypi:left", "==1.0", json!({}));
    assert_ne!(verdict, yes, "{why}");
    for id in ["v/url", "v/uv", "v/part"] {
        let core = core_on(&f, &f.graph, &[id], Arm::Full);
        let (verdict, why) = in_range(&core, id, "pypi:left", "==1.0", json!({}));
        assert_eq!(verdict, open, "{id}: {why}");
    }
    let core = core_on(&f, &f.graph, &["v/uv"], Arm::Full);
    let rows = locked(&core, "pypi:left");
    assert_eq!(rows, ["1.0 dev", "1.0; uv version decides compile"]);
    let core = core_on(&f, &f.graph, &["v/part"], Arm::Full);
    assert_eq!(locked(&core, "pypi:left"), ["1.0 dev", by]);
}

/// The notes that build facts have on each row of `c`: with its version and
/// scope, whether one says that the project declares another version.
fn other_versions(core: &Core, repo: &str, c: &str) -> Vec<String> {
    let args = json!({"repo": repo, "coordinate": c, "include_lock_only": true});
    let a = ask(core, "lf_deps_build_facts", args);
    let rows = a["ok"]["results"]["results"].as_array();
    let rows = rows.unwrap_or_else(|| panic!("{a}")).iter();
    let mut all: Vec<String> = rows
        .map(|r| {
            let notes = r["notes"].to_string();
            let b = &r["build"];
            let value = b["value"].as_str().or(b["reason"].as_str());
            format!(
                "{} {} {}",
                value.unwrap_or("?"),
                r["scope"].as_str().unwrap(),
                notes.contains("declared_name_other_version")
            )
        })
        .collect();
    all.sort_unstable();
    all
}

/// Another version than the declared one is one that differs from it: a row for
/// another scope alone is not.
#[test]
fn the_note_on_another_version_is_for_another_version() {
    let dir = fixture_dir();
    let main = |own: &str, more: &str| {
        uv_app(
            ">=3.11",
            "",
            &format!(
                "dependencies = [{}]\n\n[package.dev-dependencies]\ndev = [{own}]\n",
                uv_need("pandas", "", "")
            ),
        ) + &uv_entry("pandas", "3.0", &format!("dependencies = [{more}]"))
    };
    let project = |dev: &str| {
        let dev = format!("[dependency-groups]\ndev = [{dev}]");
        app(">=3.11", "\"pandas\"", &dev)
    };
    let one = uv_entry("numpy", "2.4.6", "");
    let two = one.clone() + &uv_entry("numpy", "2.5.5", "");
    let forks = format!(
        "{}, {}",
        uv_need("numpy", "2.4.6", OLD),
        uv_need("numpy", "2.5.5", NEW)
    );
    let cases = [
        // One version, for two scopes.
        (
            "n/one",
            project("\"numpy\""),
            main(&uv_need("numpy", "", ""), &uv_need("numpy", "", "")) + &one,
            &["2.4.6 dev false", "2.4.6 runtime false"][..],
        ),
        // The declaration gets both.
        (
            "n/both",
            project("\"numpy\""),
            main(&forks, &forks) + &two,
            &[
                "2.4.6 runtime false",
                "2.4.6 || 2.5.5 dev false",
                "2.5.5 runtime false",
            ],
        ),
        // It gets one of them, and another package the other.
        (
            "n/other",
            project("\"numpy<2.5\""),
            main(
                &uv_need("numpy", "2.4.6", ""),
                &uv_need("numpy", "2.5.5", ""),
            ) + &two,
            &["2.4.6 dev false", "2.5.5 runtime true"],
        ),
        // It gets two, and a third is another one.
        (
            "n/third",
            project("\"numpy<2.6\""),
            main(&forks, &uv_need("numpy", "2.6.0", "")) + &two + &uv_entry("numpy", "2.6.0", ""),
            &["2.4.6 || 2.5.5 dev false", "2.6.0 runtime true"],
        ),
        // Nothing is said by a requirement that no Python has.
        (
            "n/none",
            project("\"numpy<2; python_version < '3.9'\""),
            main("", &uv_need("numpy", "", "")) + &one,
            &[
                "2.4.6 runtime false",
                "marker_left_out <2; python_version < '3.9' dev false",
            ],
        ),
        (
            "n/build",
            app(
                ">=3.11",
                "\"pandas\"",
                "[build-system]\nrequires = [\"numpy>=2\"]\n",
            ),
            main("", &uv_need("numpy", "", "")) + &one,
            &["2.4.6 runtime false", ">=2 build false"],
        ),
    ];
    let mut repos: Vec<RepoEntry> = cases
        .iter()
        .map(|(id, app, lock, _)| repo(&dir, id, &[("pyproject.toml", app), ("uv.lock", lock)]))
        .collect();
    // The same without a certain version: 1.0 is that of the declaration.
    let left = poetry_entry("left", "1.0", "") + &poetry_entry("left", "2.0", "");
    let tool = poetry_entry("tool", "1.0", "[package.dependencies]\nleft = \"<2\"\n");
    let dev = "[tool.poetry.group.dev.dependencies]\nleft = {version = \"<2\", markers = \"sys_platform == 'win32'\"}\n";
    let web = poetry_entry("web", "1.0", "[package.dependencies]\nleft = \"*\"\n");
    repos.push(repo(
        &dir,
        "n/open",
        &[
            ("pyproject.toml", &poetry_app("web = \"*\"", dev)),
            ("poetry.lock", &(left + &tool + &web + POETRY_END)),
        ],
    ));
    // Either version may be there, and one of them is that of the declaration.
    let odd = "left = {version = \"<2\", markers = \"python_version in '3.11 3.12'\"}\nweb = \"*\"";
    let dev = "[tool.poetry.group.dev.dependencies]\nleft = \"<2\"\n";
    repos.push(repo(
        &dir,
        "n/either",
        &[
            (
                "pyproject.toml",
                &poetry_app(&odd.replace("left", "old"), dev),
            ),
            (
                "poetry.lock",
                &(poetry_entry("left", "1.0", "")
                    + &poetry_entry("left", "2.0", "")
                    + &poetry_entry("web", "1.0", "[package.dependencies]\nleft = \"*\"\n")
                    + &poetry_entry("old", "1.0", "[package.dependencies]\nleft = \"<2\"\n")
                    + POETRY_END),
            ),
        ],
    ));
    let f = build(&dir, repos);
    let either: &[&str] = &[
        "1.0 dev false",
        "1.0 || 2.0 runtime false",
        "1.0 || 2.0 runtime false",
    ];
    let open: &[&str] = &[
        "1.0 dev false",
        "2.0 runtime true",
        "locked_version_not_said 1.0; or none runtime false",
    ];
    let mut wrong = Vec::new();
    let named = cases
        .iter()
        .map(|(id, _, _, want)| (*id, "pypi:numpy", *want));
    for (id, c, want) in named.chain([
        ("n/open", "pypi:left", open),
        ("n/either", "pypi:left", either),
    ]) {
        let core = core_on(&f, &f.graph, &[id], Arm::Full);
        let mut want = want.to_vec();
        want.sort_unstable();
        let got = other_versions(&core, id, c);
        if got != want {
            wrong.push(format!("{id}: {got:?}, not {want:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A requirement for none of the `environments` of uv is not installed. Those of
/// a workspace are the ones of its root.
#[test]
fn a_requirement_outside_the_environments_of_uv_is_left_out() {
    let dir = fixture_dir();
    let project = |name: &str, marker: &str, uv: &str| {
        format!(
            "[project]\nname = \"{name}\"\nversion = \"0\"\nrequires-python = \">=3.11\"\ndependencies = [\"left>=1{marker}\"]\n\n[build-system]\nrequires = [\"left>=1{marker}\"]\n\n{uv}\n"
        )
    };
    let linux =
        "[tool.uv]\nenvironments = [\"sys_platform == 'linux'\", \"sys_platform == 'darwin'\"]\n";
    let win = "; sys_platform == 'win32'";
    let root = format!("{linux}\n[tool.uv.workspace]\nmembers = [\"libs/*\"]\n");
    let one = |marker: &str, uv: &str| vec![("pyproject.toml", project("app", marker, uv))];
    let member = |uv: &str, marker: &str, own: &str| {
        vec![
            ("pyproject.toml", project("app", "", uv)),
            ("libs/m/pyproject.toml", project("m", marker, own)),
        ]
    };
    let poetry = format!(
        "{linux}\n[tool.poetry.dependencies]\nleft = {{version = \">=1\", markers = \"sys_platform == 'win32'\"}}\n"
    );
    let table = format!(
        "[tool.poetry]\nname = \"app\"\n\n[tool.poetry.dependencies]\nleft = {{version = \">=1\", markers = \"sys_platform == 'win32'\"}}\n\n[build-system]\nrequires = [\"left>=1\"]\n\n{linux}"
    );
    let cases = [
        // Poetry does not read them.
        (
            "e/table",
            vec![("pyproject.toml", table)],
            "pyproject.toml",
            false,
        ),
        ("e/win", one(win, linux), "pyproject.toml", true),
        (
            "e/unlimited",
            one(win, "[tool.uv]\n"),
            "pyproject.toml",
            false,
        ),
        (
            "e/none",
            one(win, "[tool.uv]\nenvironments = []\n"),
            "pyproject.toml",
            false,
        ),
        // Where a text stands for a list.
        (
            "e/text",
            one(
                win,
                "[tool.uv]\nenvironments = \"sys_platform == 'linux'\"\n",
            ),
            "pyproject.toml",
            true,
        ),
        (
            "e/linux",
            one("; sys_platform == 'linux'", linux),
            "pyproject.toml",
            false,
        ),
        (
            "e/posix",
            one("; os_name == 'nt'", linux),
            "pyproject.toml",
            true,
        ),
        (
            "e/or",
            one(
                "; sys_platform == 'win32' or python_version < '3.13'",
                linux,
            ),
            "pyproject.toml",
            false,
        ),
        ("e/plain", one("", linux), "pyproject.toml", false),
        (
            "e/python",
            one(
                "; python_version >= '3.13'",
                "[tool.uv]\nenvironments = [\"python_version < '3.13'\"]\n",
            ),
            "pyproject.toml",
            true,
        ),
        // An environment that no Python of the project is in says nothing.
        (
            "e/never",
            one(
                win,
                "[tool.uv]\nenvironments = [\"python_version < '3'\"]\n",
            ),
            "pyproject.toml",
            false,
        ),
        (
            "e/other",
            one(
                win,
                "[tool.uv]\nrequired-environments = [\"sys_platform == 'linux'\"]\n",
            ),
            "pyproject.toml",
            false,
        ),
        (
            "e/member",
            member(&root, win, ""),
            "libs/m/pyproject.toml",
            true,
        ),
        // uv does not look at those of a member.
        (
            "e/own",
            member("[tool.uv.workspace]\nmembers = [\"libs/*\"]\n", win, linux),
            "libs/m/pyproject.toml",
            false,
        ),
        (
            "e/beside",
            member(linux, win, ""),
            "libs/m/pyproject.toml",
            false,
        ),
        ("e/poetry", one(win, &poetry), "pyproject.toml", true),
    ];
    let made = cases.iter().map(|(id, files, ..)| {
        let files: Vec<_> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
        repo(&dir, id, &files)
    });
    let f = build(&dir, made.collect());
    let mut wrong = Vec::new();
    for (id, _, module, out) in &cases {
        let core = core_on(&f, &f.graph, &[id], Arm::Full);
        let args = json!({"repo": id, "coordinate": "pypi:left"});
        let a = ask(&core, "lf_deps_build_facts", args);
        let rows = a["ok"]["results"]["results"].as_array();
        let rows = rows.unwrap_or_else(|| panic!("{a}"));
        let left_out = |scope: &str| {
            let of = rows.iter().filter(|r| r["module"] == json!(module));
            let of = of.filter(|r| r["scope"] == json!(scope));
            let of: Vec<bool> = of
                .map(|r| r["build"]["reason"].to_string().contains("marker_left_out"))
                .collect();
            assert!(!of.is_empty(), "{id} {scope}: {a}");
            // Poetry does not read them.
            let count = of.iter().filter(|out| **out).count();
            assert!(count == of.len() || count == 0 || *id == "e/poetry", "{a}");
            count == 1
        };
        if left_out("compile") != *out || left_out("build") {
            wrong.push(format!("{id}: {a}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The text of an answer says what its count of rows counts.
#[test]
fn a_count_of_rows_says_that_each_scope_has_one() {
    let dir = fixture_dir();
    let lock = uv_app(
        ">=3.11",
        "",
        &format!(
            "dependencies = [{0}]\n\n[package.dev-dependencies]\ndev = [{0}]\n",
            uv_need("left", "", "")
        ),
    ) + &uv_entry("left", "1.0", "");
    let project = app(
        ">=3.11",
        "\"left\"",
        "[dependency-groups]\ndev = [\"left\"]",
    );
    let npm = "{\"name\": \"web\", \"dependencies\": {\"right\": \"1.0.0\"}}";
    let f = build(
        &dir,
        vec![
            repo(
                &dir,
                "t/py",
                &[("pyproject.toml", &project), ("uv.lock", &lock)],
            ),
            repo(&dir, "t/npm", &[("package.json", npm)]),
        ],
    );
    let core = core_on(&f, &f.graph, &["t/*"], Arm::Full);
    let said = "for each scope";
    for (repo, c, want) in [("t/py", "pypi:left", true), ("t/npm", "npm:right", false)] {
        for (tool, args) in [
            (
                "lf_deps_build_facts",
                json!({"repo": repo, "response_format": "concise"}),
            ),
            (
                "lf_deps_resolved_versions",
                json!({"coordinate": c, "response_format": "concise"}),
            ),
        ] {
            let a = ask(&core, tool, args);
            let text = a["text"].as_str().unwrap_or_else(|| panic!("{a}"));
            assert_eq!(text.contains(said), want, "{tool}: {text}");
        }
    }
}

/// An override of uv is that of its own project, in whatever folder, and a
/// lockfile has it already.
#[test]
fn an_override_of_uv_counts_for_its_folder_and_not_beside_a_lockfile() {
    let dir = fixture_dir();
    let app = "[project]\nname = \"app\"\ndependencies = [\"left>=1\"]\n\n[tool.uv]\noverride-dependencies = [\"left==3.0\"]\n";
    let lock = "version = 1\n\n[[package]]\nname = \"left\"\nversion = \"3.0\"\nsource = { registry = \"https://pypi.org/simple\" }\n";
    let f = build(
        &dir,
        vec![
            repo(&dir, "l/below", &[("sub/pyproject.toml", app)]),
            repo(
                &dir,
                "l/locked",
                &[("pyproject.toml", app), ("uv.lock", lock)],
            ),
        ],
    );
    for (id, want) in [("l/below", "unverifiable"), ("l/locked", "supported")] {
        let core = core_on(&f, &f.graph, &[id], Arm::Full);
        let direct = json!({"include_lock_only": false});
        let (verdict, why) = in_range(&core, id, "pypi:left", ">=2", direct);
        assert_eq!(verdict, want, "{id}: {why}");
        let a = ask(
            &core,
            "lf_deps_dependents",
            json!({"coordinate": "pypi:left"}),
        );
        let value = &a["ok"]["results"]["results"][0]["resolved"]["value"];
        let said = if id == "l/below" {
            ">=1 || ==3.0"
        } else {
            "3.0"
        };
        assert_eq!(value, &json!(said), "{id}: {a}");
    }
}

/// uv before 0.12.16 compares a release of macOS as a text, and later ones as a
/// version. The lockfile does not say which of them installs it.
#[test]
fn a_release_that_versions_of_uv_compare_differently_is_not_certain() {
    const PUBSUB: &str = "platform_release >= '9' and platform_release < '20'";
    let lock = |marker: &str| {
        let own = format!("dependencies = [{}]", uv_need("left", "", marker));
        uv_app(">=3.11", "", &own)
            + &uv_entry(
                "left",
                "1.0",
                &format!("dependencies = [{}]", uv_need("more", "", "")),
            )
            + &uv_entry("more", "3.0", "")
    };
    let files = |marker: &str| {
        vec![
            (
                "pyproject.toml",
                app(">=3.11", &format!("\"left<2; {marker}\""), ""),
            ),
            ("uv.lock", lock(marker)),
        ]
    };
    let mac = format!("{PUBSUB} and sys_platform == 'darwin'");
    let linux = format!("{PUBSUB} and sys_platform == 'linux'");
    let case = |id, marker: &str, left, more, says| Locked {
        id,
        files: files(marker),
        has: vec![("left", left), ("more", more)],
        says,
    };
    let open = || {
        vec![
            (
                "any",
                "pypi:left@==1.0",
                "runtime",
                "unverifiable fact_maybe",
            ),
            ("direct", "pypi:left@==1.0", "runtime", "unverifiable"),
            ("any", "pypi:more@==3.0", "runtime", "unverifiable"),
            ("any", "pypi:left@>=2", "runtime", "contradicted"),
        ]
    };
    let left: &[&str] = &["1.0; uv version decides compile"];
    let more: &[&str] = &["3.0; uv version decides runtime"];
    check_locked(&[
        case("v/any", PUBSUB, left, more, open()),
        case("v/mac", &mac, left, more, open()),
        case(
            "v/linux",
            &linux,
            &["1.0; not installed dev"],
            &["3.0; not installed dev"],
            vec![],
        ),
        case(
            "v/one",
            "platform_release >= '9'",
            &["1.0 compile"],
            &["3.0 runtime"],
            vec![("any", "pypi:left@==1.0", "runtime", "supported")],
        ),
        // Before 0.11.22 the name of a platform had an order too.
        case("v/name", "sys_platform > 'darwin'", left, more, open()),
    ]);
    let dir = fixture_dir();
    let of = files(&mac);
    let of: Vec<(&str, &str)> = of.iter().map(|(p, t)| (*p, t.as_str())).collect();
    // Another version for each Python, and none of them for certain.
    let needs = [("1.0", OLD), ("2.0", NEW)]
        .map(|(v, python)| uv_need("left", v, &format!("{python} and {mac}")))
        .join(", ");
    let forks = uv_app(">=3.11", "", &format!("dependencies = [{needs}]"))
        + &uv_entry("left", "1.0", "")
        + &uv_entry("left", "2.0", "");
    let any = app(">=3.11", &format!("\"left; {mac}\""), "");
    let made = vec![
        repo(&dir, "v/range", &of),
        repo(
            &dir,
            "v/forks",
            &[("pyproject.toml", &any), ("uv.lock", &forks)],
        ),
    ];
    let f = build(&dir, made);
    let core = core_on(&f, &f.graph, &["v/forks"], Arm::Full);
    assert_eq!(
        notes_of(&core, "v/forks", "pypi:left"),
        [
            "locked_version_not_said 1.0 || 2.0; uv version decides compile lock_multi_version marker"
        ]
    );
    let direct = |c: &str| declares(&core, "v/forks", c, "runtime").0;
    assert_eq!(direct("pypi:left@==1.0"), "unverifiable");
    assert_eq!(direct("pypi:left@>=3"), "contradicted");
    let core = core_on(&f, &f.graph, &["v/range"], Arm::Full);
    let says = |range: &str| in_range(&core, "v/range", "pypi:left", range, json!({})).0;
    assert_eq!(
        (says("==1.0"), says(">=2")),
        ("unverifiable".into(), "unverifiable".into())
    );
}

/// The notes of the build facts of `c` as `value scope notes`.
fn notes_of(core: &Core, repo: &str, c: &str) -> Vec<String> {
    let args = json!({"repo": repo, "coordinate": c, "include_lock_only": true});
    let a = ask(core, "lf_deps_build_facts", args);
    let rows = a["ok"]["results"]["results"].as_array();
    let rows = rows.unwrap_or_else(|| panic!("{a}")).iter();
    let mut all: Vec<String> = rows
        .map(|r| {
            let b = &r["build"];
            let value = b["value"].as_str().or(b["reason"].as_str());
            let notes = r["notes"].as_array().into_iter().flatten();
            let notes: Vec<_> = notes.filter_map(|n| n.as_str()).collect();
            let value = value.unwrap_or("?");
            format!(
                "{value} {} {}",
                r["scope"].as_str().unwrap(),
                notes.join(" ")
            )
        })
        .collect();
    all.sort_unstable();
    all
}

/// A declaration has the value of the rows of the lockfile, with what these say
/// of it, and the note on several versions only where there are several.
#[test]
fn a_declaration_says_what_the_rows_of_its_lockfile_say() {
    let dir = fixture_dir();
    let entry = |name: &str, version: &str, more: &str| {
        poetry_entry(name, version, "")
            .replace("python-versions", &format!("{more}\npython-versions"))
    };
    let new = POETRY_END.replace("\"2.0\"", "\"2.1\"");
    // For an extra that is not there, and again for the development.
    let twice = poetry_app(
        "left = {version = \"*\", optional = true}",
        "[tool.poetry.extras]\nx = [\"left\"]\n\n[tool.poetry.group.dev.dependencies]\nleft = \"*\"\n",
    );
    // Optional, and of no extra.
    let lone = poetry_app("solo = {version = \"*\", optional = true}", "");
    let both = poetry_app(
        "solo = {version = \"*\", optional = true}",
        "[tool.poetry.group.dev.dependencies]\nsolo = \"*\"\n",
    );
    let named_twice = twice.replace(
        "left = \"*\"\n",
        "left = {version = \"*\", markers = \"python_version < '3'\"}\n",
    );
    let forks = "left = [{version = \"<2\", markers = \"python_version < '3.12'\"}, {version = \">=2\", markers = \"python_version >= '3.12'\"}]";
    let old_and_new = poetry_entry("left", "1.0", "") + &poetry_entry("left", "2.0", "");
    let cases = [
        (
            "s/twice",
            twice.clone(),
            poetry_entry("left", "1.0", "") + "[extras]\nx = [\"left\"]\n\n" + POETRY_END,
            "pypi:left",
            &["1.0 dev", "1.0 optional"][..],
            &["1.0 dev ", "1.0 optional "][..],
            ["supported", "supported", "supported"],
        ),
        (
            "s/lone",
            lone,
            entry("solo", "1.0", "groups = [\"main\"]")
                .replace("optional = false", "optional = true")
                + &new,
            "pypi:solo",
            &["1.0; Poetry version decides runtime"],
            &[
                "locked_version_not_said 1.0; Poetry version decides optional ",
                "locked_version_not_said 1.0; Poetry version decides runtime ",
            ],
            ["unverifiable", "unverifiable", "unverifiable"],
        ),
        (
            "s/both",
            both,
            entry("solo", "1.0", "groups = [\"main\", \"dev\"]") + &new,
            "pypi:solo",
            &["1.0 dev", "1.0; Poetry version decides runtime"],
            &[
                "1.0 dev ",
                "locked_version_not_said 1.0; Poetry version decides optional ",
                "locked_version_not_said 1.0; Poetry version decides runtime ",
            ],
            ["supported", "unverifiable", "supported"],
        ),
        // Only groups have it: one version, though each has a row.
        (
            "s/groups",
            poetry_app(
                "solo = {version = \"*\", optional = true}",
                "[tool.poetry.group.dev.dependencies]\nsolo = \"*\"\n\n[tool.poetry.group.test.dependencies]\nsolo = \"*\"\n",
            ),
            entry("solo", "1.0", "groups = [\"dev\", \"test\"]") + &new,
            "pypi:solo",
            &["1.0 dev", "1.0 test"],
            &["1.0 dev ", "1.0 optional ", "1.0 test "],
            ["supported", "unverifiable", "supported"],
        ),
        (
            "s/named",
            named_twice,
            poetry_entry("left", "1.0", "") + "[extras]\nx = [\"left\"]\n\n" + POETRY_END,
            "pypi:left",
            &["1.0 dev", "1.0 optional"],
            &[
                "1.0 dev ",
                "1.0 optional ",
                "marker_left_out *; python_version < '3' dev ",
            ],
            ["supported", "supported", "supported"],
        ),
        (
            "s/forks",
            poetry_app(
                forks,
                "[tool.poetry.group.dev.dependencies]\nleft = \"*\"\n",
            ),
            old_and_new + POETRY_END,
            "pypi:left",
            &["1.0 compile", "1.0 dev", "2.0 compile", "2.0 dev"],
            &[
                "1.0 compile ",
                "1.0 || 2.0 dev lock_multi_version",
                "2.0 compile ",
            ],
            ["supported", "supported", "supported"],
        ),
    ];
    let made = cases.iter().map(|(id, app, lock, ..)| {
        repo(&dir, id, &[("pyproject.toml", app), ("poetry.lock", lock)])
    });
    let f = build(&dir, made.collect());
    for (id, _, _, c, rows, facts, says) in &cases {
        let core = core_on(&f, &f.graph, &[id], Arm::Full);
        assert_eq!(locked(&core, c), *rows, "{id}");
        assert_eq!(notes_of(&core, id, c), *facts, "{id}");
        // A claim about a scope, and one about what is declared for it.
        let exact = format!("{c}@==1.0");
        for (scope, want) in ["all", "runtime", "dev"].iter().zip(says) {
            let any = depends(&core, id, &exact, scope).0;
            assert_eq!(any, *want, "{id} {scope}");
            // The declaration stands where the lockfile has no row for it, and one
            // for no version of Python supports nothing itself.
            let want = match (*id, *scope) {
                ("s/named", "dev") => "unverifiable",
                _ => want,
            };
            if *id != "s/groups" {
                assert_eq!(declares(&core, id, &exact, scope).0, want, "{id} {scope}");
            }
        }
    }
}

/// The version that a requirements file pins is one that the project declares,
/// and the lockfile beside it can have another one.
#[test]
fn a_pin_that_differs_from_the_lockfile_is_told_at_its_row() {
    let dir = fixture_dir();
    let two = uv_app(
        ">=3.11",
        "",
        &format!("dependencies = [{}]", uv_need("web", "", "")),
    ) + &uv_entry(
        "web",
        "1.0",
        &format!("dependencies = [{}]", uv_need("left", "", "")),
    ) + &uv_entry("left", "2.0", "");
    let py = app(">=3.11", "\"web\"", "");
    let cases = [
        ("q/other", "left==1.0\n", true),
        ("q/same", "left==2.0\n", false),
        // The same version in other words.
        ("q/zeros", "left==2.0.0\n", false),
        ("q/any", "left\n", false),
        ("q/range", "left>=1\n", false),
        ("q/older", "left<2\n", true),
        (
            "q/one-of",
            "left==1.0; python_version < '3.12'\nleft==2.0; python_version >= '3.12'\n",
            false,
        ),
        (
            "q/none-of",
            "left==1.0; python_version < '3.12'\nleft==3.0; python_version >= '3.12'\n",
            true,
        ),
        // pip reads the file for a Python that the project is not for, too.
        ("q/left-out", "left==1.0; python_version < '3.9'\n", true),
        (
            "q/place",
            "left @ https://example.com/left-1.0.tar.gz\n",
            false,
        ),
        ("q/web", "web==0.9\n", false),
        ("q/dev", "web==1.0\n", true),
        ("q/dev-same", "left==2.0\n", false),
        ("q/dev-other", "left==3.0\n", true),
        ("q/own", "left==1.0\n", true),
        ("q/own-same", "left==2.0\n", false),
        ("q/own-any", "left\n", false),
        ("q/own-web", "web==1.0\n", false),
    ];
    // The project gets another version for the development.
    let dev = app(
        ">=3.11",
        "\"web\"",
        "[dependency-groups]\ndev = [\"left<2\"]",
    );
    let own = format!(
        "dependencies = [{}]\n\n[package.dev-dependencies]\ndev = [{}]",
        uv_need("web", "", ""),
        uv_need("left", "1.0", "")
    );
    let three = uv_app(">=3.11", "", &own)
        + &uv_entry(
            "web",
            "1.0",
            &format!("dependencies = [{}]", uv_need("left", "2.0", "")),
        )
        + &uv_entry("left", "1.0", "")
        + &uv_entry("left", "2.0", "");
    // Or the same one, which has a row for each scope.
    let own = dev.replace("left<2", "left");
    let one = two.replace(
        "\n[[package]]\nname = \"web\"",
        &format!(
            "\n[package.dev-dependencies]\ndev = [{}]\n\n[[package]]\nname = \"web\"",
            uv_need("left", "", "")
        ),
    );
    assert_ne!(one, two);
    let made = cases.iter().map(|(id, pins, _)| {
        let (py, lock) = match id.split('-').next() {
            Some("q/dev") => (&dev, &three),
            Some("q/own") => (&own, &one),
            _ => (&py, &two),
        };
        let files = [
            ("pyproject.toml", py.as_str()),
            ("requirements.txt", *pins),
            ("uv.lock", lock.as_str()),
        ];
        repo(&dir, id, &files)
    });
    let f = build(&dir, made.collect());
    let mut wrong = Vec::new();
    for (id, pins, want) in &cases {
        let core = core_on(&f, &f.graph, &[id], Arm::Full);
        let args = json!({"repo": id, "coordinate": "pypi:left", "include_lock_only": true});
        let a = ask(&core, "lf_deps_build_facts", args);
        let rows = a["ok"]["results"]["results"].as_array().unwrap().iter();
        let locked: Vec<bool> = rows
            .filter(|r| r["role"] == "lock_only" && r["build"]["value"] == "2.0")
            .map(|r| {
                r["notes"]
                    .to_string()
                    .contains("declared_name_other_version")
            })
            .collect();
        if locked != [*want] {
            wrong.push(format!("{id} {pins}: {locked:?} {a}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Repositories for `lf_deps_impact`: `i/lib` publishes a Python package that
/// `i/mid` uses, which publishes one for npm that `i/web` uses.
const IMPACT: &[(&str, Files)] = &[
    (
        "i/lib",
        &[(
            "pyproject.toml",
            "[project]\nname = \"left\"\nversion = \"1.0.0\"\n",
        )],
    ),
    (
        "i/mid",
        &[
            (
                "pyproject.toml",
                "[project]\nname = \"mid\"\nversion = \"1\"\ndependencies = [\"left>=1\"]\n",
            ),
            ("package.json", r#"{"name": "mid", "version": "1.0.0"}"#),
        ],
    ),
    (
        "i/web",
        &[(
            "package.json",
            r#"{"name": "web", "version": "1.0.0", "dependencies": {"mid": "^1.0.0"}}"#,
        )],
    ),
    // Beside them, each with a file that may hide a dependent.
    (
        "j/computed",
        &[(
            "setup.py",
            "from setuptools import setup\nsetup(name='app', install_requires=open('requirements.in').read().split())\n",
        )],
    ),
    ("j/broken", &[("package.json", "{\n")]),
    (
        "j/tests",
        &[
            ("pyproject.toml", "[project]\nname = \"t\"\n"),
            ("tests/a/pyproject.toml", "[project\n"),
        ],
    ),
    // The name of what it publishes is computed.
    (
        "k/named",
        &[(
            "setup.py",
            "from setuptools import setup\nsetup(name=N, install_requires=[])\n",
        )],
    ),
];

fn impact_fixture(dir: &Path, shown: impl Fn(&str) -> bool) -> Built {
    let made = IMPACT.iter().filter(|(id, _)| shown(id));
    build(dir, made.map(|(id, files)| repo(dir, id, files)).collect())
}

/// `lf_deps_impact` counts who declares what a repository publishes, so a file
/// that may declare it and has no row is told, as `lf_deps_dependents` does.
#[test]
fn impact_tells_of_files_that_may_hide_a_dependent() {
    let dir = fixture_dir();
    let f = impact_fixture(&dir, |_| true);
    let on = |rules: &[&str], arm: Arm| core_on(&f, &f.graph, rules, arm);
    let impact = |rules: &[&str], args: Value| ask(&on(rules, Arm::Deps), "lf_deps_impact", args);
    let lib = || json!({"repo": "i/lib"});

    let a = impact(&["i/*"], lib());
    assert!(reasons(&a).is_empty(), "{a}");
    assert_eq!(a["ok"]["results"]["total"], json!(2), "{a}");

    // The entry is the one of `lf_deps_dependents`.
    let rules = &["i/lib", "j/computed"][..];
    let a = impact(rules, lib());
    assert_eq!(reasons(&a), ["computed_dependency"], "{a}");
    assert_eq!(a["ok"]["results"]["total"], json!(0), "{a}");
    let args = json!({"coordinate": "pypi:left"});
    let b = ask(&on(rules, Arm::Deps), "lf_deps_dependents", args);
    assert_eq!(a["ok"]["skipped"], b["ok"]["skipped"], "{a} {b}");
    assert!(
        a["text"]
            .as_str()
            .unwrap()
            .contains("j/computed@main:setup.py"),
        "{a}"
    );

    // One of an ecosystem that it does not publish to hides nothing, unless a
    // repository on the way publishes to it.
    let a = impact(&["i/lib", "j/broken"], lib());
    assert!(reasons(&a).is_empty(), "{a}");
    let all = &["i/*", "j/broken"][..];
    let a = impact(all, lib());
    assert_eq!(reasons(&a), ["manifest_not_read"], "{a}");
    let args = json!({"coordinate": "npm:mid"});
    let b = ask(&on(all, Arm::Deps), "lf_deps_dependents", args);
    assert_eq!(a["ok"]["skipped"], b["ok"]["skipped"], "{a} {b}");
    // Who uses that repository is not looked for with a depth of one.
    let a = impact(all, json!({"repo": "i/lib", "max_depth": 1}));
    assert!(
        a["ok"]["skipped"] == json!([]) && a["ok"]["results"]["depth_capped"] == json!(true),
        "{a}"
    );
    let a = impact(all, json!({"repo": "i/mid"}));
    assert_eq!(reasons(&a), ["manifest_not_read"], "{a}");

    // What it publishes is not known itself.
    let a = impact(&["k/named", "i/lib"], json!({"repo": "k/named"}));
    assert_eq!(reasons(&a), ["computed_name"], "{a}");

    // The files of tests count when they are asked for.
    for (wide, want) in [(false, &[][..]), (true, &["manifest_not_read"])] {
        let args = json!({"repo": "i/lib", "include_nonprimary": wide});
        let a = impact(&["i/lib", "j/tests"], args);
        assert_eq!(reasons(&a), want, "{a}");
    }

    // The frozen arms answer as they did.
    for repo in ["i/lib", "k/named"] {
        let a = ask(
            &on(&["*/*"], Arm::Deps1),
            "lf_deps_impact",
            json!({"repo": repo}),
        );
        assert!(reasons(&a).is_empty(), "{a}");
    }
}

/// A file of a repository or of a ref that the caller cannot see changes no
/// byte of what `lf_deps_impact` says.
#[test]
fn impact_tells_of_no_hidden_file() {
    let (dir, bare) = (fixture_dir(), fixture_dir());
    let all = impact_fixture(&dir, |_| true);
    let few = impact_fixture(&bare, |id| id.starts_with("i/"));
    let args = |repo: &str| {
        let one = json!({"repo": repo, "max_depth": 1});
        let wide = json!({"repo": repo, "include_nonprimary": true});
        [json!({"repo": repo}), one, wide]
    };
    let calls: Vec<(&str, Value)> = ["i/lib", "i/mid", "i/web", "k/named"]
        .iter()
        .flat_map(|r| args(r))
        .map(|a| ("lf_deps_impact", a))
        .collect();
    assert_hidden_is_absent(&all, &few, &["i/*"], &calls);
    let core = core_on(&all, &all.graph, &["i/*"], Arm::Full);
    assert!(reasons(&ask(&core, "lf_deps_impact", json!({"repo": "i/lib"}))).is_empty());

    // The same for another ref of a repository that the caller sees.
    let dir = fixture_dir();
    let mut lib = repo(&dir, "i/lib", IMPACT[0].1);
    let hidden = repo(&dir, "i/hidden", IMPACT[3].1);
    let (to, from) = (dir.join("i_lib"), dir.join("i_hidden"));
    git(
        &to,
        &[
            "fetch",
            "-q",
            from.to_str().unwrap(),
            "main:refs/heads/secret",
        ],
    );
    lib.refs.push(RefEntry {
        name: "refs/heads/secret".into(),
        ..hidden.refs[0].clone()
    });
    let f = build(&dir, vec![lib]);
    let said = |rules: &[&str]| {
        let core = core_on(&f, &f.graph, rules, Arm::Deps);
        reasons(&ask(&core, "lf_deps_impact", json!({"repo": "i/lib"})))
    };
    assert_eq!(said(&["i/lib"]), ["computed_dependency"]);
    assert!(said(&["i/lib@refs/heads/main"]).is_empty());
}

/// `lf_deps_impact` follows git submodules, so a `.gitmodules` that was not
/// read is told, as `lf_deps_dependents` does; one that the caller cannot see
/// changes no byte.
#[test]
fn impact_tells_of_a_gitmodules_that_was_not_read() {
    type Of<'a> = &'a [(&'a str, &'a str)];
    let url =
        |of: &str| format!("[submodule \"x\"]\n\tpath = x\n\turl = https://h.invalid/{of}.git\n");
    let (lib, sup) = (url("i_lib"), url("j_sup"));
    let large = format!("{lib}{}", "# padding\n".repeat(27_000));
    assert!(large.len() > 256 * 1024);
    let broken = lib.replace("\"]", "");
    let text: Of = &[("README.md", "text\n")];
    let with = |body| vec![(".gitmodules", body), ("x", SUBMODULE)];
    let (read, large, broken) = (with(&lib), with(&large), with(&broken));
    let behind = with(&sup);
    let all: [(&str, Of); 5] = [
        ("i/lib", text),
        ("j/sup", &read),
        ("k/large", &large),
        ("l/broken", &broken),
        ("m/behind", &behind),
    ];
    let made = |dir: &Path, ids: &[&str]| {
        let of = all.iter().filter(|(id, _)| ids.contains(id));
        build(dir, of.map(|(id, files)| repo(dir, id, files)).collect())
    };
    let dir = fixture_dir();
    let f = made(&dir, &all.map(|(id, _)| id));
    let said = |rules: &[&str], arm: Arm, tool: &str, args: Value| {
        ask(&core_on(&f, &f.graph, rules, arm), tool, args)
    };
    let one = |repo: &str| json!({"repo": repo});

    // Those that are read hide nothing.
    let a = said(
        &["i/lib", "j/sup", "m/behind"],
        Arm::Deps,
        "lf_deps_impact",
        one("i/lib"),
    );
    assert_eq!(a["ok"]["results"]["total"], json!(2), "{a}");
    assert!(
        reasons(&a).is_empty() && a["ok"]["complete"] == json!(true),
        "{a}"
    );

    // One that is not read is told with the entry of `lf_deps_dependents`,
    // also where it can only hide who uses a dependent.
    for hides in ["k/large", "l/broken"] {
        for (rules, total, of) in [
            (&["i/lib", hides][..], 0, "i_lib"),
            (&["i/lib", "j/sup", hides], 1, "j_sup"),
        ] {
            let a = said(rules, Arm::Deps, "lf_deps_impact", one("i/lib"));
            assert_eq!(a["ok"]["results"]["total"], json!(total), "{a}");
            assert_eq!(reasons(&a), ["manifest_not_read"], "{a}");
            assert_eq!(a["ok"]["complete"], json!(false), "{a}");
            let file = format!("{hides}@main:.gitmodules");
            assert!(a["text"].as_str().unwrap().contains(&file), "{a}");
            let args = json!({"coordinate": format!("git-submodule:h.invalid/{of}")});
            let b = said(rules, Arm::Deps, "lf_deps_dependents", args);
            assert_eq!(a["ok"]["skipped"], b["ok"]["skipped"], "{a} {b}");
        }
    }
    // The frozen arms answer as they did.
    let a = said(&["*/*"], Arm::Deps1, "lf_deps_impact", one("i/lib"));
    assert!(reasons(&a).is_empty(), "{a}");

    // In a repository that the caller cannot see.
    let bare = fixture_dir();
    let few = made(&bare, &["i/lib", "j/sup"]);
    let calls = ["i/lib", "j/sup"].map(|r| ("lf_deps_impact", one(r)));
    assert_hidden_is_absent(&f, &few, &["i/lib", "j/sup"], &calls);
    let a = said(
        &["i/lib", "j/sup"],
        Arm::Deps,
        "lf_deps_impact",
        one("i/lib"),
    );
    assert!(
        reasons(&a).is_empty() && a["ok"]["complete"] == json!(true),
        "{a}"
    );

    // In a ref that the caller cannot see, of a repository that it sees.
    let build_with = |secret: Option<Of>| {
        let dir = fixture_dir();
        let mut user = repo(&dir, "j/user", text);
        if let Some(files) = secret {
            let hidden = repo(&dir, "j/hidden", files);
            let (to, from) = (dir.join("j_user"), dir.join("j_hidden"));
            let from = from.to_str().unwrap();
            git(&to, &["fetch", "-q", from, "main:refs/heads/secret"]);
            user.refs.push(RefEntry {
                name: "refs/heads/secret".into(),
                ..hidden.refs[0].clone()
            });
        }
        let lib = repo(&dir, "i/lib", text);
        let b = build(&dir, vec![lib, user]);
        (dir, b)
    };
    let (_bare, bare) = build_with(None);
    for files in [&large, &broken] {
        let (_dir, f) = build_with(Some(files));
        let main = &["i/lib", "j/user@refs/heads/main"][..];
        assert_hidden_is_absent(&f, &bare, main, &[("lf_deps_impact", one("i/lib"))]);
        for (rules, want) in [
            (main, &[][..]),
            (&["i/lib", "j/user"], &["manifest_not_read"]),
        ] {
            let core = core_on(&f, &f.graph, rules, Arm::Deps);
            let a = ask(&core, "lf_deps_impact", one("i/lib"));
            assert_eq!(reasons(&a), want, "{a}");
            assert_eq!(a["ok"]["complete"], json!(want.is_empty()), "{a}");
        }
    }
}
