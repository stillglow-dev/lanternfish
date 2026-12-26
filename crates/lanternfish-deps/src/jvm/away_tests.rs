//! Build logic of which a part is a link or a submodule. The layouts of
//! [`ADDS`] are short forms of ones that were built with Gradle 8.14.3 and all
//! files in place: there the plugin or the helper adds a dependency to a
//! script that is noted here.

use super::JvmParser;
use crate::model::{SnapshotId, not_in_full};
use crate::parser::{EcosystemParser, FileKind, Gitlink, Limits, ParseInput, SourceFile};

type Files = &'static [(&'static str, &'static str)];
/// The files of the build logic, the other files, what is away, and the
/// scripts that are noted.
type Layout = (Files, Files, &'static str, &'static [&'static str]);

const OWN: &str = "plugins { id 'org.ex.own' }\n";
const PINNED: &str = "plugins { id 'org.ex.own' version '1.0' }\n";
const ALIAS: &str = "plugins { alias(libs.plugins.own) }\n";
const CALLS: &str = "org.ex.Helper.deps(project)\n";
const JAVA: &str = "plugins { id 'java' }\n";
const MAKES: &str = "plugins { id 'groovy-gradle-plugin' }\n";
const CLASS: &str =
    "class Own implements Plugin<Project> { public void apply(Project p) { Helper.deps(p); } }\n";
const LOGIC: &str = "includeBuild 'build-logic'\n";
/// Something of a build that is read, and does nothing.
const PLAIN: &str = "class A {}\n";

/// A `buildSrc` of one project, and one with a project of its own.
const SRC: Files = &[("buildSrc/build.gradle", MAKES)];
const SRC_CONV: Files = &[
    ("buildSrc/settings.gradle", "include 'conv'\n"),
    ("buildSrc/build.gradle", JAVA),
    ("buildSrc/conv/build.gradle", MAKES),
];
/// An included build, one with a project, and one that includes another.
const INC: Files = &[
    ("settings.gradle", LOGIC),
    ("build-logic/settings.gradle", ""),
    ("build-logic/build.gradle", MAKES),
    ("build-logic/a/src/main/java/A.java", PLAIN),
];
const INC_CONV: Files = &[
    ("settings.gradle", LOGIC),
    ("build-logic/settings.gradle", "include 'conv'\n"),
    ("build-logic/conv/build.gradle", MAKES),
];
const NESTED: Files = &[
    ("settings.gradle", "includeBuild 'build-logic'\n"),
    (
        "build-logic/settings.gradle",
        "includeBuild '../gradle/base'\n",
    ),
    ("build-logic/build.gradle", MAKES),
    ("build-logic/src/main/java/org/ex/Own.java", CLASS),
    ("gradle/base/settings.gradle", ""),
    ("gradle/base/build.gradle", MAKES),
    ("gradle/base/a/src/main/java/A.java", PLAIN),
];
/// A plugin that is read, with a helper that is not.
const READ: Files = &[
    ("buildSrc/build.gradle", MAKES),
    ("buildSrc/src/main/java/org/ex/Own.java", CLASS),
];
const READ_INC: Files = &[
    ("settings.gradle", "includeBuild 'build-logic'\n"),
    ("build-logic/settings.gradle", ""),
    ("build-logic/build.gradle", MAKES),
    ("build-logic/src/main/java/org/ex/Own.java", CLASS),
];
const ROOT: &[&str] = &["build.gradle"];

const ADDS: &[Layout] = &[
    // `buildSrc`, by what is away and how it is used.
    (&[], &[("build.gradle", OWN)], "buildSrc", ROOT),
    (SRC, &[("build.gradle", OWN)], "buildSrc/src", ROOT),
    (
        SRC,
        &[("build.gradle", OWN)],
        "buildSrc/src/main/java/org",
        ROOT,
    ),
    (
        &[],
        &[("build.gradle", OWN)],
        "buildSrc/build.gradle.kts",
        ROOT,
    ),
    (&[], &[("build.gradle", OWN)], "buildSrc/build.gradle", ROOT),
    (
        SRC,
        &[("build.gradle", "apply plugin: org.ex.Own\n")],
        "buildSrc/src",
        ROOT,
    ),
    (SRC, &[("build.gradle", CALLS)], "buildSrc/src", ROOT),
    (
        SRC,
        &[(
            "build.gradle",
            "import static org.ex.Helper.deps\ndeps(project)\n",
        )],
        "buildSrc/src",
        ROOT,
    ),
    (
        SRC,
        &[("build.gradle.kts", "common()\n")],
        "buildSrc/src",
        &["build.gradle.kts"],
    ),
    (
        SRC,
        &[("build.gradle.kts", "plugins { own }\n")],
        "buildSrc/src",
        &["build.gradle.kts"],
    ),
    (
        SRC,
        &[("build.gradle", "'common'(project)\n")],
        "buildSrc/src",
        ROOT,
    ),
    (
        SRC,
        &[(
            "build.gradle",
            "println \"${[1].each { it }.each { Helper.deps(project) }}\"\n",
        )],
        "buildSrc/src",
        ROOT,
    ),
    (
        SRC,
        &[
            ("a/build.gradle", "apply from: 'x.gradle'\n"),
            ("a/x.gradle", "apply plugin: 'org.ex.own'\n"),
        ],
        "buildSrc/src",
        &["a/build.gradle"],
    ),
    (
        &[],
        &[("app/build.gradle", OWN)],
        "app/buildSrc",
        &["app/build.gradle"],
    ),
    // A project of `buildSrc`, wherever it is.
    (
        SRC_CONV,
        &[("build.gradle", OWN)],
        "buildSrc/conv",
        &["build.gradle", "buildSrc/settings.gradle"],
    ),
    (
        SRC_CONV,
        &[("build.gradle", OWN)],
        "buildSrc/conv/src",
        ROOT,
    ),
    (
        &[
            (
                "buildSrc/settings.gradle",
                "include 'conv'\nproject(':conv').projectDir = file('../ext/conv')\n",
            ),
            ("ext/conv/build.gradle", MAKES),
        ],
        &[("build.gradle", OWN)],
        "ext/conv/src",
        ROOT,
    ),
    (
        &[("buildSrc/settings.gradle", "includeFlat 'conv'\n")],
        &[("build.gradle", OWN)],
        "conv",
        &["build.gradle", "buildSrc/settings.gradle"],
    ),
    (
        &[
            ("buildSrc/settings.gradle", "include 'conv'\n"),
            ("buildSrc/conv/settings.gradle", ""),
            ("buildSrc/conv/build.gradle", MAKES),
        ],
        &[("build.gradle", OWN)],
        "buildSrc/conv/src",
        ROOT,
    ),
    // An included build. Gradle ignores the version there.
    (INC, &[("build.gradle", OWN)], "build-logic/src", ROOT),
    (INC, &[("build.gradle", PINNED)], "build-logic/src", ROOT),
    (
        INC,
        &[("build.gradle", PINNED)],
        "build-logic/src/main/java/org",
        ROOT,
    ),
    (
        &[("settings.gradle", LOGIC)],
        &[("build.gradle", PINNED)],
        "build-logic",
        ROOT,
    ),
    (
        INC,
        &[
            ("build.gradle", ALIAS),
            (
                "gradle/libs.versions.toml",
                "[plugins]\nown = \"org.ex.own:1.0\"\n",
            ),
        ],
        "build-logic/src",
        ROOT,
    ),
    (
        &[
            (
                "settings.gradle",
                "pluginManagement { includeBuild 'build-logic'\n plugins { id 'org.ex.own' version '1.0' } }\n",
            ),
            ("build-logic/build.gradle", MAKES),
        ],
        &[("build.gradle", OWN)],
        "build-logic/src",
        ROOT,
    ),
    (
        &[("settings.gradle", "includeBuild 'tools/build-logic'\n")],
        &[("build.gradle", PINNED)],
        "tools",
        ROOT,
    ),
    // Settings that include some build, before they run.
    (
        &[(
            "settings.gradle",
            "pluginManagement { includeBuild(\"$x/y\") }\nplugins { id 'x' version '1' }\n",
        )],
        &[],
        "x",
        &["settings.gradle"],
    ),
    // Gradle ignores a version too where only `buildSrc` includes the build.
    (
        &[
            (
                "buildSrc/settings.gradle",
                "includeBuild '../build-logic'\n",
            ),
            ("buildSrc/build.gradle", JAVA),
            ("build-logic/build.gradle", MAKES),
        ],
        &[("build.gradle", PINNED)],
        "build-logic/src",
        ROOT,
    ),
    // In Groovy: the line of an import counts whatever its names are.
    (
        SRC,
        &[("build.gradle", "import static org.ex.helper.deps\ndeps()\n")],
        "buildSrc/src",
        ROOT,
    ),
    // The classes of an included build come with a plugin of it, or by a
    // `buildscript` block.
    (
        INC,
        &[(
            "build.gradle",
            "buildscript { dependencies { classpath 'org.ex:x:1' } }\norg.ex.Helper.deps(project)\n",
        )],
        "build-logic/src",
        ROOT,
    ),
    (
        INC,
        &[(
            "build.gradle",
            "plugins { id 'org.ex.own' apply false }\norg.ex.Helper.deps(project)\n",
        )],
        "build-logic/src",
        ROOT,
    ),
    (
        INC,
        &[
            ("build.gradle", "plugins { id 'org.ex.own' apply false }\n"),
            ("a/build.gradle", CALLS),
        ],
        "build-logic/src",
        &["a/build.gradle", "build.gradle"],
    ),
    // Its projects.
    (
        INC_CONV,
        &[("build.gradle", PINNED)],
        "build-logic/conv",
        &["build-logic/settings.gradle", "build.gradle"],
    ),
    (
        INC_CONV,
        &[("build.gradle", PINNED)],
        "build-logic/conv/src",
        ROOT,
    ),
    (
        &[
            ("settings.gradle", LOGIC),
            (
                "build-logic/settings.gradle",
                "['conv'].each { n ->\n  include n\n  project(\":$n\").projectDir = new File(settingsDir, \"../ext/$n\")\n}\n",
            ),
            ("ext/conv/build.gradle", MAKES),
        ],
        &[("build.gradle", PINNED)],
        "ext/conv/src",
        ROOT,
    ),
    (
        &[
            ("settings.gradle", LOGIC),
            (
                "build-logic/settings.gradle",
                "def n = 'conv'\nincludeFlat \"$n\"\n",
            ),
            ("conv/build.gradle", MAKES),
        ],
        &[("build.gradle", PINNED)],
        "conv/src",
        ROOT,
    ),
    (
        &[
            ("settings.gradle", LOGIC),
            (
                "build-logic/settings.gradle",
                "if (true) include 'conv'\nproject(':conv').projectDir = file('../ext/conv')\n",
            ),
        ],
        &[("build.gradle", PINNED)],
        "ext/conv/src",
        ROOT,
    ),
    (
        &[
            ("settings.gradle", LOGIC),
            (
                "build-logic/settings.gradle",
                "include 'conv'\nproject(':conv').setProjectDir(file('../ext/conv'))\n",
            ),
        ],
        &[("build.gradle", PINNED)],
        "ext/conv/src",
        ROOT,
    ),
    (
        &[
            ("settings.gradle", LOGIC),
            ("build-logic/settings.gradle", "apply from: 's.gradle'\n"),
            ("build-logic/s.gradle", "includeFlat 'conv'\n"),
        ],
        &[("build.gradle", PINNED)],
        "conv/src",
        ROOT,
    ),
    (
        &[
            ("settings.gradle", LOGIC),
            (
                "build-logic/settings.gradle",
                "['conv'].each { include it }\n",
            ),
        ],
        &[("build.gradle", PINNED)],
        "build-logic/conv",
        &["build-logic/settings.gradle", "build.gradle"],
    ),
    // A build that an included one includes, one beside it, and `buildSrc`.
    (NESTED, &[("build.gradle", PINNED)], "gradle/base/src", ROOT),
    (NESTED, &[("build.gradle", OWN)], "gradle/base", ROOT),
    (
        &[
            ("settings.gradle", LOGIC),
            ("build-logic/settings.gradle", "includeBuild '../base'\n"),
            ("build-logic/build.gradle", OWN),
            ("base/build.gradle", MAKES),
        ],
        &[],
        "base/src",
        &["build-logic/build.gradle"],
    ),
    (
        &[
            (
                "settings.gradle",
                "includeBuild 'build-logic'\nincludeBuild 'lib'\n",
            ),
            ("build-logic/build.gradle", MAKES),
            ("lib/settings.gradle", ""),
        ],
        &[("lib/build.gradle", OWN)],
        "build-logic/src",
        &["lib/build.gradle"],
    ),
    (
        INC,
        &[("buildSrc/build.gradle", OWN)],
        "build-logic/src",
        &["buildSrc/build.gradle"],
    ),
    (
        &[
            ("buildSrc/settings.gradle", "includeBuild '../base'\n"),
            ("base/settings.gradle", ""),
            ("buildSrc/build.gradle", MAKES),
            ("buildSrc/src/main/java/org/ex/Own.java", CLASS),
        ],
        &[("build.gradle", OWN)],
        "base",
        ROOT,
    ),
    (
        &[
            ("settings.gradle", LOGIC),
            ("build-logic/settings.gradle", ""),
            ("build-logic/build.gradle", OWN),
        ],
        &[("build.gradle", PINNED)],
        "build-logic/buildSrc",
        &["build-logic/build.gradle", "build.gradle"],
    ),
    // `buildSrc` of `buildSrc`, and settings that are a link.
    (
        &[("buildSrc/build.gradle", CALLS)],
        &[("build.gradle", OWN)],
        "buildSrc/buildSrc",
        &["build.gradle", "buildSrc/build.gradle"],
    ),
    (&[], &[("build.gradle", PINNED)], "settings.gradle", ROOT),
    (
        &[
            ("settings.gradle", LOGIC),
            ("build-logic/build.gradle", MAKES),
        ],
        &[("build.gradle", PINNED)],
        "build-logic/settings.gradle",
        ROOT,
    ),
    // What the settings of the logic apply says where its projects are.
    (
        &[
            ("settings.gradle", LOGIC),
            ("build-logic/settings.gradle", "apply from: 's.gradle'\n"),
            ("build-logic/s.gradle", "include 'conv'\n"),
        ],
        &[("build.gradle", PINNED)],
        "build-logic/conv",
        ROOT,
    ),
    (
        &[
            ("settings.gradle", LOGIC),
            ("build-logic/settings.gradle", "apply from: 's.gradle'\n"),
            (
                "build-logic/s.gradle",
                "rootProject.children.each { it.projectDir = file(\"../ext/$it.name\") }\n",
            ),
        ],
        &[("build.gradle", PINNED)],
        "ext/conv",
        ROOT,
    ),
    (
        &[
            ("settings.gradle", LOGIC),
            ("build-logic/settings.gradle", "apply from: 's.gradle'\n"),
            (
                "build-logic/s.gradle",
                "rootProject.children.each { it.setProjectDir(file(\"../ext/$it.name\")) }\n",
            ),
        ],
        &[("build.gradle", PINNED)],
        "ext/conv",
        ROOT,
    ),
    // A project that is moved twice is in the last place.
    (
        &[
            ("settings.gradle", LOGIC),
            (
                "build-logic/settings.gradle",
                "include 'conv'\nproject(':conv').projectDir = file('../a')\nproject(':conv').projectDir = file('../ext/conv')\n",
            ),
        ],
        &[("build.gradle", PINNED)],
        "ext/conv/src",
        ROOT,
    ),
    (
        &[
            ("settings.gradle", LOGIC),
            (
                "build-logic/settings.gradle",
                "include 'conv'\nif (file('a').exists()) project(':conv').projectDir = file('../a')\nelse project(':conv').projectDir = file('../b')\n",
            ),
        ],
        &[("build.gradle", PINNED)],
        "a/src",
        ROOT,
    ),
    // A project of the build that is not below it, and one beside that.
    (
        &[
            (
                "app/settings.gradle",
                "includeBuild '../build-logic'\nincludeFlat 'a'\n",
            ),
            ("build-logic/build.gradle", MAKES),
        ],
        &[("a/build.gradle", PINNED)],
        "build-logic/src",
        &["a/build.gradle"],
    ),
    (
        &[
            ("app/settings.gradle", "includeFlat 'a'\ninclude 'b'\n"),
            ("app/buildSrc/build.gradle", MAKES),
        ],
        &[("a/build.gradle", OWN), ("app/b/build.gradle", JAVA)],
        "app/buildSrc/src",
        &["a/build.gradle", "app/b/build.gradle"],
    ),
    // An included build gives this version to its plugins.
    (
        SRC,
        &[
            ("build.gradle", ALIAS),
            (
                "gradle/libs.versions.toml",
                "[plugins]\nown = \"org.ex.own:unspecified\"\n",
            ),
        ],
        "buildSrc/src",
        ROOT,
    ),
    // The rest of the logic is read, and says nothing of it.
    (
        READ,
        &[("build.gradle", OWN)],
        "buildSrc/src/main/java/org/ex/h",
        ROOT,
    ),
    (
        READ_INC,
        &[("build.gradle", PINNED)],
        "build-logic/src/main/java/org/ex/h",
        ROOT,
    ),
    (
        &[
            ("buildSrc/build.gradle", MAKES),
            ("buildSrc/src/main/groovy/org.ex.own.gradle", CALLS),
        ],
        &[("build.gradle", OWN)],
        "buildSrc/src/main/java",
        ROOT,
    ),
    (
        READ,
        &[(
            "build.gradle",
            "def h = new org.ex.h.Helper()\nh.deps(project)\n",
        )],
        "buildSrc/src/main/java/org/ex/h",
        ROOT,
    ),
    // Settings: a plugin of theirs, and builds that are not known.
    (
        &[
            (
                "settings.gradle",
                "pluginManagement { includeBuild 'build-logic' }\nplugins { id 'org.ex.own' version '1.0' }\n",
            ),
            ("build-logic/build.gradle", MAKES),
        ],
        &[("build.gradle", JAVA)],
        "build-logic/src",
        &["settings.gradle"],
    ),
    (
        &[("settings.gradle", "def d = 'plugs'\nincludeBuild d\n")],
        &[("build.gradle", PINNED)],
        "plugs",
        ROOT,
    ),
    (
        &[
            ("settings.gradle", "apply from: 's.gradle'\n"),
            ("s.gradle", "includeBuild 'plugs'\n"),
        ],
        &[("build.gradle", PINNED)],
        "plugs/src",
        ROOT,
    ),
    (
        &[
            (
                "settings.gradle",
                "pluginManagement { includeBuild 'build-logic' }\nplugins { id 'org.ex.set' }\n",
            ),
            ("build-logic/build.gradle", MAKES),
            (
                "build-logic/src/main/groovy/org.ex.set.settings.gradle",
                "includeBuild 'plugs'\n",
            ),
        ],
        &[("build.gradle", PINNED)],
        "plugs",
        ROOT,
    ),
    // The same by a class.
    (
        &[
            (
                "settings.gradle",
                "pluginManagement { includeBuild 'build-logic' }\nplugins { id 'org.ex.set' }\n",
            ),
            ("build-logic/build.gradle", MAKES),
            (
                "build-logic/src/main/java/S.java",
                "class S implements Plugin<Settings> { public void apply(Settings s) { s.includeBuild(\"plugs\"); } }\n",
            ),
        ],
        &[("build.gradle", PINNED)],
        "plugs",
        ROOT,
    ),
    // A script of one project that adds to another.
    (
        SRC,
        &[
            (
                "a/build.gradle",
                "project(':c') { org.ex.Helper.deps(it) }\n",
            ),
            ("c/build.gradle", ""),
        ],
        "buildSrc/src",
        &["a/build.gradle", "c/build.gradle"],
    ),
    (
        &[
            ("app/settings.gradle", "includeFlat 'a'\n"),
            ("app/buildSrc/build.gradle", MAKES),
        ],
        &[
            (
                "app/build.gradle",
                "subprojects { apply plugin: 'org.ex.own' }\n",
            ),
            ("a/build.gradle", ""),
        ],
        "app/buildSrc/src",
        &["a/build.gradle", "app/build.gradle"],
    ),
    // Other folders of sources.
    (
        &[
            ("settings.gradle", LOGIC),
            (
                "build-logic/build.gradle",
                "plugins { id 'java-gradle-plugin' }\nsourceSets { extra }\njar { from sourceSets.extra.output }\n",
            ),
        ],
        &[("build.gradle", PINNED)],
        "build-logic/src/extra",
        ROOT,
    ),
    (
        &[
            ("settings.gradle", LOGIC),
            (
                "build-logic/build.gradle",
                "plugins { id 'groovy' }\napply from: 'more/x.gradle'\n",
            ),
        ],
        &[("build.gradle", PINNED)],
        "build-logic/more",
        &["build-logic/build.gradle", "build.gradle"],
    ),
];

/// What can add nothing. The scripts are those of a build that has logic.
const ADDS_NOTHING: &[Layout] = &[
    // Gradle's own plugins and names only.
    (
        SRC,
        &[(
            "build.gradle",
            "plugins { id 'java-library' }\ngroup = 'org.ex'\nversion = '1.0'\ndef kind = 'x'\nrepositories { mavenCentral() }\ndependencies { api libs.a.b }\ntasks.named('test') { useJUnitPlatform() }\ntasks.register('go') { doLast { println \"$kind ${project.version}\" } }\n",
        )],
        "buildSrc/src",
        &[],
    ),
    // Gradle refuses a version for a plugin that `buildSrc` has.
    (SRC, &[("build.gradle", PINNED)], "buildSrc/src", &[]),
    (
        SRC,
        &[
            ("build.gradle", ALIAS),
            (
                "gradle/libs.versions.toml",
                "[plugins]\nown = \"org.ex.own:1.0\"\n",
            ),
        ],
        "buildSrc/src",
        &[],
    ),
    (
        SRC,
        &[
            (
                "build.gradle",
                "plugins { id 'org.ex.own' version '1.0' apply false }\n",
            ),
            ("a/build.gradle", OWN),
        ],
        "buildSrc/src",
        &[],
    ),
    (
        SRC,
        &[
            (
                "settings.gradle",
                "pluginManagement { plugins { id 'org.ex.own' version '1.0' } }\n",
            ),
            ("build.gradle", OWN),
        ],
        "buildSrc/src",
        &[],
    ),
    (
        SRC,
        &[(
            "build.gradle",
            "plugins { alias libs.plugins.x apply false }\n",
        )],
        "buildSrc/src",
        &[],
    ),
    // A settings plugin includes builds, and this build does not apply it.
    (
        &[
            (
                "x/build-logic/src/main/groovy/org.ex.set.settings.gradle",
                "includeBuild 'plugs'\n",
            ),
            ("settings.gradle", "include 'a'\n"),
        ],
        &[("a/build.gradle", PINNED)],
        "docs",
        &[],
    ),
    // No part of the logic.
    (INC, &[("build.gradle", OWN)], "docs", &[]),
    (INC, &[("build.gradle", OWN)], ".claude/skills", &[]),
    (INC, &[("build.gradle", OWN)], "AGENTS.md", &[]),
    (INC, &[("build.gradle", OWN)], "src/main/cpp/lib", &[]),
    (INC, &[("build.gradle", OWN)], "build-logic/docs", &[]),
    (INC, &[("build.gradle", OWN)], "build-logic/src/test", &[]),
    (INC, &[("build.gradle", OWN)], "build-logic2/src", &[]),
    (
        INC,
        &[
            ("build.gradle", OWN),
            ("samples/app/settings.gradle", ""),
            ("samples/app/build.gradle", OWN),
        ],
        "samples/app/src/main/java",
        &[],
    ),
    // A sample includes the build, which has a link among its papers.
    (
        &[
            ("samples/settings.gradle", "includeBuild '..'\n"),
            ("settings.gradle", "include 'a'\n"),
        ],
        &[("samples/build.gradle", PINNED), ("a/build.gradle", JAVA)],
        "docs/papers",
        &[],
    ),
    // The logic of another build, and of the logic itself.
    (
        SRC,
        &[
            ("build.gradle", OWN),
            ("other/settings.gradle", ""),
            ("other/build.gradle", OWN),
        ],
        "other/buildSrc/src",
        &["other/build.gradle"],
    ),
    (INC, &[("build.gradle", OWN)], "build-logic/buildSrc", &[]),
    // Without a plugin a script has no class of an included build, and that
    // build has none of its own plugins, nor has its `buildSrc`.
    (INC, &[("build.gradle", CALLS)], "build-logic/src", &[]),
    (
        INC,
        &[
            ("build-logic/a/build.gradle", OWN),
            ("build-logic/buildSrc/build.gradle", OWN),
        ],
        "build-logic/src",
        &[],
    ),
    // Settings run before the builds that they include are known.
    (
        &[
            (
                "settings.gradle",
                "plugins { id 'x' version '1' }\nincludeBuild 'build-logic'\nfoo()\n",
            ),
            ("build-logic/build.gradle", MAKES),
        ],
        &[("build.gradle", JAVA)],
        "build-logic/src",
        &[],
    ),
    // What `pluginManagement` includes is there for that build only.
    (
        &[
            (
                "settings.gradle",
                "pluginManagement { includeBuild 'build-logic' }\nincludeBuild 'other'\n",
            ),
            ("build-logic/build.gradle", MAKES),
            ("other/settings.gradle", ""),
        ],
        &[
            ("other/build.gradle", PINNED),
            ("buildSrc/build.gradle", PINNED),
        ],
        "build-logic/src",
        &[],
    ),
    // In Groovy nothing of `buildSrc` has a name but its classes.
    (
        SRC,
        &[("build.gradle", "'common'()\ncommon()\nfoo { bar 1 }\n")],
        "buildSrc/src",
        &[],
    ),
    // Nor has a settings script any before it has a plugin, and a plugin that
    // is not applied adds nothing.
    (
        &[
            (
                "settings.gradle",
                "pluginManagement { includeBuild 'build-logic' }\norg.ex.Helper.deps(settings)\n",
            ),
            ("build-logic/build.gradle", MAKES),
        ],
        &[(
            "build.gradle",
            "plugins { id 'org.ex.own' version '1' apply false }\n",
        )],
        "build-logic/src",
        &[],
    ),
    // `pluginManagement` ends, and an agent's folder is no build.
    (
        &[(
            "settings.gradle",
            "pluginManagement { repositories { } }\nplugins { id 'x' version '1' }\nincludeBuild(\"$x/y\")\n",
        )],
        &[],
        "x",
        &[],
    ),
    (
        &[(
            "settings.gradle",
            "pluginManagement { includeBuild(\"$x/y\") }\nplugins { id 'x' version '1' }\n",
        )],
        &[],
        ".claude/skills",
        &[],
    ),
    // The settings place every project, and none is there.
    (
        &[
            ("settings.gradle", LOGIC),
            (
                "build-logic/settings.gradle",
                "include 'conv'\nproject(':conv').projectDir = file('../ext/conv')\n",
            ),
        ],
        &[("build.gradle", OWN)],
        "ext/other",
        &[],
    ),
];

fn notes(files: &[(&str, &str)], links: &[String], submodules: &[String]) -> Vec<String> {
    let file = |(path, text): &(&str, &str)| SourceFile {
        path: (*path).into(),
        blob_oid: "a".repeat(40),
        kind: FileKind::Manifest,
        bytes: text.as_bytes().to_vec(),
    };
    let link = |path: &String| Gitlink {
        path: path.clone(),
        is_text: true,
        commit: "c".repeat(40),
    };
    let out = JvmParser.parse(&ParseInput {
        snapshot: &SnapshotId {
            repo_id: "h/r".into(),
            ref_name: "refs/heads/main".into(),
            commit: "c".repeat(40),
        },
        files: &files.iter().map(file).collect::<Vec<_>>(),
        unread: &[],
        gitlinks: &submodules.iter().map(link).collect::<Vec<_>>(),
        symlinks: links,
        superproject_url: "",
        limits: &Limits::DEFAULT,
    });
    let open = out.diagnostics.iter();
    // That settings move projects in a way which is not read is another note.
    let open = open.filter(|d| {
        d.message.starts_with(not_in_full::PREFIX) && d.message != not_in_full::MEMBERS
    });
    let mut paths: Vec<String> = open.map(|d| d.provenance.path.clone()).collect();
    paths.sort();
    paths.dedup();
    paths
}

/// A link and a submodule count in the same way, and without one nothing of
/// the layouts that add nothing is noted either.
#[test]
fn logic_that_is_away_is_noted_where_it_can_be_used() {
    let mut wrong = Vec::new();
    let mut all = 0;
    for (logic, more, away, want) in ADDS.iter().chain(ADDS_NOTHING) {
        let files: Vec<(&str, &str)> = logic.iter().chain(*more).copied().collect();
        let away = [(*away).to_string()];
        // Only what is away makes the difference. A folder that two builds can
        // have is noted without it too.
        let before = notes(&files, &[], &[]);
        let new = |w: &&str| !before.iter().any(|b| b == w);
        if !want.is_empty() && !want.iter().any(new) {
            wrong.push(format!("{files:?} without {away:?}: {before:?}"));
        }
        all += want.len();
        let more = before.iter().map(|b| &b[..]);
        let mut want: Vec<&str> = want.iter().copied().chain(more).collect();
        want.sort_unstable();
        want.dedup();
        let (link, submodule) = (notes(&files, &away, &[]), notes(&files, &[], &away));
        if link != want || submodule != want {
            wrong.push(format!(
                "{away:?} of {files:?}: {link:?} {submodule:?}, not {want:?}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // A stored graph is only rebuilt under another version. Who changes what
    // is noted raises it, and then writes both numbers here.
    assert_eq!((crate::facts::RESOLVER_VERSION, all), ("59", 83));
}

/// What a Kotlin script can call without an import when `buildSrc` has it. Of
/// each kind forms were built with Gradle 8.14.9 and 9.2.1, and added a
/// dependency there.
#[test]
fn kotlin_names_of_gradle_count_only_where_and_as_gradle_has_them() {
    let mut wrong = Vec::new();
    let run = |script: &str| {
        let more = [("build.gradle.kts", script)];
        let files: Vec<(&str, &str)> = SRC.iter().chain(&more).copied().collect();
        let [before, after] =
            [&[][..], &["buildSrc/src".to_string()]].map(|a| notes(&files, a, &[]));
        (before.is_empty(), !after.is_empty())
    };
    for script in [
        // A name that only a block of something else has, in every place.
        "license()",
        "license { }",
        // What Gradle has in settings or in `dependencies` only.
        "include(\"x\")",
        "includeFlat(\"x\")",
        "println(settings)",
        "startParameter.taskNames",
        "enableFeaturePreview(\"x\")",
        "platform(\"g:b:1\")",
        "enforcedPlatform(\"g:b:1\")",
        "gradleApi()",
        "localGroovy()",
        "testFixtures(\"x\")",
        "tasks.jar { platform(\"g:b:1\") }",
        "plugins { java }\njava { license() }",
        // What another block has, and what no plugin makes.
        "java { vendor }",
        "java { languageVersion }",
        "publishing { publications { pom { scm { id } } } }",
        "publishing { publications { pom { scm { name } } } }",
        "publishing { publications { pom { licenses { license { id } } } } }",
        "publishing { publications { pom { developers { developer { distribution } } } } }",
        "repositories { ivy { artifactUrls } }",
        "repositories { ivy { mavenContent { } } }",
        "repositories { maven { content { releasesOnly() } } }",
        "repositories { maven { content { snapshotsOnly() } } }",
        "repositories { maven { from(\"x\") } }",
        "dependencies { constraints { because(\"x\") } }",
        "tasks { jar }",
        "sourceSets { main }",
        "main",
        "url = \"x\"",
        "from(\"x\")",
        "named(\"x\")",
        "first()",
        "allprojects { license() }",
        "if (true) { license() }",
        "listOf(1).forEach { if (it > 0) { url } }",
        "tasks { license() }",
        "tasks { from(\"x\") }",
        "tasks.license()",
        "tasks.jar { developers() }",
        "tasks.jar { gradlePluginPortal() }",
        "println(\"${license()}\")",
        "println(\"${listOf(\"${license()}\")}\")",
        "println(\"$main\")",
        // A bracket in a string of a template, and too many in one another.
        "println(\"${listOf(\"{\")}\")",
        "\"${\"${\"${\"${license()}\"}\"}\"}\"",
        // Another number of arguments, or none, or another kind.
        "project(\"x\", 1)",
        "project(1)",
        "project()",
        "project(\"x\", \"y\") { }",
        "repositories<String>()",
        "exclude(\"x\")",
        "main.toString()",
        "project(\"x\", \"y\", \"z\")",
        "dependencies { project(\"x\", 1) }",
        "dependencies { implementation(\"x:y:1\", 1) }",
        "repositories()",
        "project.repositories()",
        "project.license",
        "project.url = \"x\"",
        "this.from(\"x\")",
        "rootProject.project(\"x\", 1)",
        "version(\"a\")",
        "group { }",
        "include(1)",
        "plugins(\"x\")",
        "configurations(\"x\")",
        "project { }",
        "apply(\"x\")",
        // What Gradle has in another kind of script or block, on a project.
        "project.include(\"x\")",
        "rootProject.include(\"x\")",
        "project.platform(\"g:a:1\")",
        // What a block of another kind has.
        "plugins { java }\njava { args(\"x\") }",
        "java { from(\"x\") }",
        "java { toolchain { args(\"x\") } }",
        "application { args(\"x\") }",
        "base { into(\"x\") }",
        "base { archivesBaseName = \"x\" }",
        "signing { from(\"x\") }",
        "gradlePlugin { from(\"x\") }",
        "artifacts { from(\"x\") }",
        "repositories { maven { content { args(\"x\") } } }",
        "repositories { exclusiveContent { args(\"x\") } }",
        "publishing { publications { create<MavenPublication>(\"x\") { pom { groupId = \"x\" } } } }",
        "dependencies { named(\"x\") }",
        "repositories { create(\"x\") }",
        "allprojects { create(\"x\") }",
        "repositories { maven { credentials { create(\"x\") } } }",
        // Functions of a string or a list are none by themselves.
        "format(\"x\")",
        "trim()",
        "takeIf { true }",
        "dependencies { format(\"x\") }",
        "repositories { format(\"x\") }",
        "tasks { replace(\"x\", \"y\") }",
        "dependencies { common(\"x\") }",
        "dependencies { replace(\"g:a:1\") }",
        // No name of Gradle, or none of Gradle 9.
        "eventDate",
        "filterKeysOnly",
        "tasks.jar { instruction = \"x\" }",
        "archivesBaseName",
        "tasks.jar { fileMode = 420 }",
        "release",
        "force(\"x\")",
        // Signs.
        "project += \"x\"",
        "project + \"x\"",
        "project[\"x\"]",
        "project to \"x\"",
        "+\"x\"",
        "println(\"a\")\n+\"x\"",
        "println(listOf(1).map {\n+\"x\"\n})",
        "tasks -= \"x\"",
        "tasks + \"x\"",
        "file(\"x\") + \"y\"",
        "version + \"x\"",
        "configurations += \"x:y:1\"",
        "configurations[\"api\"] = \"x:y:1\"",
        "objects += \"x\"",
        // On a value that has it not.
        "\"x:y:1\".add()",
        "libs.common(project)",
        "libs.common { }",
        "libs()",
        "\"common\"()",
        // The project is given away.
        "libs.first(project)",
        "Category.add(project)",
        "Category.add(this)",
        "Category.add(rootProject)",
        "Category.add(tasks.jar.project)",
        "Category.add(configurations)",
        "Files(project)",
        "subprojects.forEach { project -> Category.add(project) }",
        "val p = project",
        "println(\"${Category.add(project)}\")",
    ] {
        if run(script) != (true, true) {
            wrong.push(script);
        }
    }
    for script in [
        "group = \"g\"\nversion = \"1\"\ndescription = name + \"x\"",
        "repositories { mavenCentral(); maven { url = uri(\"x\"); credentials { username = \"x\" } } }",
        "dependencies { implementation(libs.a.b); api(platform(\"g:a:1\")); testImplementation(project(\":x\")) }",
        "java { toolchain { languageVersion.set(JavaLanguageVersion.of(17)) }; withSourcesJar() }",
        "tasks.test { useJUnitPlatform(); jvmArgs(\"-Xmx1g\"); testLogging { events(\"failed\") } }",
        "tasks.named<Jar>(\"jar\") { from(\"x\"); manifest { attributes(\"A\" to \"b\") } }",
        "tasks { named(\"x\") { enabled = false } }",
        "tasks.withType<JavaCompile>().configureEach { options.compilerArgs.add(\"-Xlint\") }",
        "tasks.withType<JavaCompile>().configureEach { options.compilerArgs += listOf(\"-Xlint\") }",
        "tasks.register(\"x\") { doLast { println(\"hi ${project.version} $name $project\") } }",
        "publishing { publications { create<MavenPublication>(\"x\") { pom { name = \"x\"; licenses { license { name = \"x\" } }; developers { developer { id = \"x\" } } } } } }",
        "defaultTasks(\"a\", \"b\")",
        "dependencies { constraints { println(platform(\"g:a:1\")) } }",
        "plugins { java; checkstyle }",
        "plugins { id(\"java\") version \"1\" apply false }",
        "tasks { wrapper { enabled = false } }",
        "dependencies { implementation(platform(\"g:a:1\")); if (x) { api(enforcedPlatform(\"g:a:1\")) } }\nval x = true",
        "dependencies { implementation(\"g:a:1\") { because(\"x\") }; compileOnly(gradleApi()) }",
        "repositories { google { content { includeGroupByRegex(\"a.*\"); includeGroupAndSubgroups(\"b\"); excludeModule(\"c\", \"d\") } } }",
        "repositories { maven { setUrl(\"x\"); mavenContent { releasesOnly() } } }",
        "publishing { publications { create<MavenPublication>(\"x\") { pom { scm { connection = \"x\"; url = \"y\" }; developers { developer { email = \"x\" } } } } } }",
        "plugins { `maven-publish` }",
        "plugins { java }\napply(plugin = \"idea\")",
        "@Deprecated(\"x\")\nval a = 1",
        "val b = tasks.jar.group + \"/y\"",
        "val c = project.configurations\nval d = tasks.jar.configurations",
        "val f = files(\"a\") + files(\"b\")\nval s = \"a\" + project.name + 1",
        "var n = 1\nn += 1\nn++\nval m = -1",
        "val x: String by project\nval z by extra(\"z\")\nextra[\"y\"] = files(1)",
        "configure(rootProject) { version = \"1\" }",
        "tasks.withType<JavaCompile>().configureEach { options.release.set(17) }",
        "tasks.withType<JavaCompile>().configureEach { options { release = 17 } }",
        "configurations.all { resolutionStrategy { force(\"g:a:1\") } }",
        "val d: Directory = layout.projectDirectory",
        "val y = version.toString().takeIf { it != \"x\" }",
        "val e = \"x\".takeIf { true }",
        "plugins { java }\nsourceSets { main { java { srcDir(\"x\"); exclude(\"y\") } } }",
        "java { sourceCompatibility = JavaVersion.VERSION_17; withJavadocJar(); disableAutoTargetJvm() }",
        "application { mainClass.set(\"x\"); applicationDefaultJvmArgs = listOf(\"-x\") }",
        "base { archivesName = \"x\" }",
        "signing { useGpgCmd(); sign(publishing.publications) }",
        "configurations { create(\"x\"); named(\"y\") { isTransitive = false } }",
        "repositories { named(\"x\") }",
        "dependencies { add(\"api\", create(\"g:a:1\")) }",
        "dependencies { custom(\"g:a:1\"); kapt(\"g:a:1\") }",
        "val some by configurations.creating\ndependencies { some(\"g:a:1\"); some(\"x\") }",
        "gradlePlugin { plugins { create(\"x\") { id = \"x\"; implementationClass = \"X\" } } }",
        "testing { suites { named(\"test\") { } } }",
        "publishing { publications { create<MavenPublication>(\"x\") { pom { packaging = \"pom\" } } } }",
        "val v = libs.versions.x.get()\nif (project == rootProject) println(v)",
        "@file:Suppress(\"x\")\nval a = listOf(\"b\",\n\"c\"\n+ \"d\")",
        "plugins { java }\nsourceSets { main { java.srcDir(\"x\") } }\ntasks { jar { from(\"y\") } }\nval go by tasks.registering(Copy::class) { from(\"x\") }",
    ] {
        if run(script) != (true, false) {
            wrong.push(script);
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n    "));
}

/// The sources of an included build are looked at only in folders with a usual
/// name. Of another one a helper can come with a plugin that is read.
#[test]
fn a_helper_of_a_build_that_is_not_looked_at_is_noted() {
    const SETTINGS: &str = "includeBuild 'buildLogic'\n";
    const CONV: &str = "buildLogic/src/main/groovy/conv.gradle";
    const USES: &str = "plugins { id 'conv' }\n";
    let run = |settings: &str, conv: &str, script: &str, more: &[(&str, &str)]| {
        let mut files = vec![
            ("settings.gradle", settings),
            ("build.gradle", script),
            ("a/build.gradle", JAVA),
            ("buildLogic/settings.gradle", ""),
            ("buildLogic/build.gradle", MAKES),
            (CONV, conv),
        ];
        files.retain(|f| !f.1.is_empty() || f.0 != CONV);
        files.extend(more);
        notes(&files, &[], &[])
    };
    let helper = "plugins { id 'conv' }\norg.ex.Common.on(project)\n";
    assert_eq!(run(SETTINGS, JAVA, helper, &[]), ROOT);
    // By the plugin itself, and by the settings.
    assert_eq!(
        run(SETTINGS, "org.ex.Common.on(project)\n", USES, &[]),
        ROOT
    );
    let calls = "pluginManagement { includeBuild 'buildLogic' }\nplugins { id 'set' }\norg.ex.Common.settings(it)\n";
    assert_eq!(run(calls, JAVA, USES, &[]), ["settings.gradle"]);
    // By way of other builds.
    let through = [
        ("other/settings.gradle", "includeBuild '../third'\n"),
        ("third/settings.gradle", "includeBuild '../buildLogic'\n"),
    ];
    let other = "includeBuild 'other'\n";
    assert_eq!(run(other, JAVA, helper, &through), ROOT);
    // A `buildscript` block takes classes without a plugin.
    let takes =
        "buildscript { dependencies { classpath 'org.ex:b:1' } }\norg.ex.Common.on(project)\n";
    assert_eq!(run(SETTINGS, "", takes, &[]), ROOT);
    // In a project that is not below its build.
    let flat = [
        (
            "w/settings.gradle",
            "includeBuild '../buildLogic'\nincludeFlat 'p'\n",
        ),
        ("p/build.gradle", helper),
    ];
    assert_eq!(run("", JAVA, JAVA, &flat), ["p/build.gradle"]);
    // A function of any name is there when the plugin sets some.
    let named = "plugins { id 'conv' }\ncommonDeps()\n";
    assert!(run(SETTINGS, JAVA, named, &[]).is_empty());
    for sets in [
        "ext.other = 1\n",
        "extensions.add('other', 1)\n",
        "project.metaClass.other = 1\n",
    ] {
        assert_eq!(run(SETTINGS, sets, named, &[]), ROOT, "{sets}");
    }
    // Where the sources are looked at, they say what the helper does.
    let read = [
        ("settings.gradle", LOGIC),
        ("build.gradle", helper),
        ("build-logic/build.gradle", MAKES),
        ("build-logic/src/main/groovy/conv.gradle", JAVA),
        ("build-logic/src/main/java/A.java", PLAIN),
    ];
    assert!(notes(&read, &["docs".to_string()], &[]).is_empty());
    // Of Gradle's own names, and of a build that is not included, nothing.
    assert!(run(SETTINGS, JAVA, USES, &[]).is_empty());
    assert!(run("", JAVA, helper, &[]).is_empty());
    assert!(run(SETTINGS, "", "org.ex.Common.on(project)\n", &[]).is_empty());
}

/// Which scripts have the plugins and the classes of an included build whose
/// sources are not looked at. Every layout was built with Gradle 8.14.3 and
/// 9.2.1: where one is noted the helper adds a dependency there, and
/// elsewhere Gradle refuses the script or the helper is not there.
#[test]
fn a_build_is_used_only_where_gradle_has_it() {
    const PLUG: &str = "plugins { id 'conv' }\norg.ex.Hide.on(project)\n";
    const SET: &str = "plugins { id 'convs' }\norg.ex.Hide.settings(settings)\n";
    const SET_CALLS: &str = "org.ex.Hide.settings(settings)\n";
    const REG: &str = "includeBuild 'cp'\n";
    const MANAGED: &str = "pluginManagement { includeBuild 'cp' }\n";
    const CLASSPATH: &str =
        "buildscript { dependencies { classpath 'org.ex:cp:1' } }\norg.ex.Hide.on(project)\n";
    let run = |files: &[(&str, &str)]| {
        let mut all = vec![
            ("cp/settings.gradle", ""),
            ("cp/build.gradle", MAKES),
            ("cp/src/main/groovy/conv.gradle", ""),
            ("cp/src/main/groovy/convs.settings.gradle", ""),
        ];
        all.retain(|(p, _)| !files.iter().any(|f| f.0 == *p));
        all.extend(files);
        notes(&all, &[], &[])
    };
    let applies_set = "pluginManagement { includeBuild 'cp' }\nplugins { id 'convs' }\n";
    let both = format!("{REG}includeBuild 'j'\n");
    let managed = format!("{MANAGED}includeBuild 'j'\n");
    let own = format!("{MANAGED}{SET}");
    let own_names = format!("{MANAGED}org.ex.Hide.settings(settings)\n");
    let own_pinned =
        format!("{MANAGED}plugins {{ id 'convs' version '1' }}\norg.ex.Hide.settings(settings)\n");
    let own_other = format!(
        "{MANAGED}plugins {{ id 'org.other' version '1' }}\norg.ex.Hide.settings(settings)\n"
    );
    let late = format!("{SET}{REG}");
    let shared = "pluginManagement { includeBuild 'mid' }\n";
    let shared_set = format!("{shared}{SET}");
    let mid = ("mid/settings.gradle", "includeBuild '../cp'\n");
    let project = |s| vec![("settings.gradle", s), ("build.gradle", PLUG)];
    let settings = |s| vec![("settings.gradle", s)];
    let with = |mut a: Vec<(&'static str, &'static str)>, b: &[(&'static str, &'static str)]| {
        a.extend(b);
        a
    };
    // The strings live as long as the test.
    let keep = |s: String| -> &'static str { s.leak() };
    let (both, managed) = (keep(both), keep(managed));
    let set: &'static str = "settings.gradle";
    let sets: &[&str] = &["settings.gradle"];
    #[allow(clippy::type_complexity)]
    let layouts: Vec<(Vec<(&str, &str)>, &[&str])> = vec![
        // Its own scripts, and its `buildSrc`.
        (with(settings(REG), &[("cp/a/build.gradle", PLUG)]), &[]),
        (with(settings(MANAGED), &[("cp/a/build.gradle", PLUG)]), &[]),
        (
            with(settings(REG), &[("cp/buildSrc/build.gradle", PLUG)]),
            &[],
        ),
        // Whoever includes it, beside it, or in it.
        (project(REG), ROOT),
        (project(MANAGED), ROOT),
        (
            with(
                settings(both),
                &[("j/settings.gradle", ""), ("j/build.gradle", PLUG)],
            ),
            &["j/build.gradle"],
        ),
        (
            with(
                settings(managed),
                &[("j/settings.gradle", ""), ("j/build.gradle", PLUG)],
            ),
            &[],
        ),
        (
            with(settings(REG), &[("buildSrc/build.gradle", PLUG)]),
            &["buildSrc/build.gradle"],
        ),
        (
            with(settings(MANAGED), &[("buildSrc/build.gradle", PLUG)]),
            &[],
        ),
        // By way of another.
        (with(project("includeBuild 'mid'\n"), &[mid]), ROOT),
        (with(project(shared), &[mid]), ROOT),
        (
            with(
                settings("pluginManagement { includeBuild 'mid' }\nincludeBuild 'j'\n"),
                &[mid, ("j/settings.gradle", ""), ("j/build.gradle", PLUG)],
            ),
            &["j/build.gradle"],
        ),
        (
            with(
                settings("includeBuild 'j'\n"),
                &[
                    ("buildSrc/settings.gradle", "includeBuild '../cp'\n"),
                    ("j/settings.gradle", ""),
                    ("j/build.gradle", PLUG),
                    ("build.gradle", PLUG),
                ],
            ),
            ROOT,
        ),
        (
            with(
                settings("pluginManagement { includeBuild 'mid'; includeBuild 'j' }\n"),
                &[mid, ("j/settings.gradle", ""), ("j/build.gradle", PLUG)],
            ),
            &["j/build.gradle"],
        ),
        (
            with(
                settings(keep(shared_set.clone())),
                &[
                    (
                        "mid/settings.gradle",
                        "pluginManagement { includeBuild '../p' }\n",
                    ),
                    ("p/settings.gradle", "includeBuild '../cp'\n"),
                ],
            ),
            sets,
        ),
        // Two that are included beside each other.
        (
            with(
                settings(both),
                &[
                    ("j/settings.gradle", ""),
                    ("j/build.gradle", MAKES),
                    ("j/src/main/groovy/jconv.gradle", ""),
                    ("j/a/build.gradle", PLUG),
                    (
                        "cp/a/build.gradle",
                        "plugins { id 'jconv' }\norg.ex.Hide.on(project)\n",
                    ),
                ],
            ),
            &[
                "cp/a/build.gradle",
                "cp/build.gradle",
                "j/a/build.gradle",
                "j/build.gradle",
            ],
        ),
        // Logic that is read. What its `pluginManagement` includes is no
        // library of it, and a build it includes has it, but not itself.
        (
            vec![
                (set, LOGIC),
                (
                    "build-logic/settings.gradle",
                    "pluginManagement { includeBuild '../cp' }\n",
                ),
                ("build-logic/build.gradle", MAKES),
                ("build-logic/src/main/java/A.java", PLAIN),
                ("build-logic/src/main/groovy/lconv.gradle", ""),
                (
                    "build.gradle",
                    "plugins { id 'lconv' }\norg.ex.Hide.on(project)\n",
                ),
            ],
            &[],
        ),
        (
            vec![
                (set, LOGIC),
                ("build-logic/settings.gradle", "includeBuild '../cp'\n"),
                ("build-logic/build.gradle", MAKES),
                ("build-logic/src/main/java/A.java", PLAIN),
                ("build-logic/src/main/groovy/lconv.gradle", ""),
                (
                    "cp/a/build.gradle",
                    "plugins { id 'lconv' }\norg.ex.Hide.on(project)\n",
                ),
            ],
            &[],
        ),
        // Builds that include each other.
        (
            vec![
                ("cp/settings.gradle", "includeBuild '../j'\n"),
                ("j/settings.gradle", "includeBuild '../cp'\n"),
                ("j/build.gradle", MAKES),
                ("j/src/main/groovy/jconv.gradle", ""),
                (
                    "cp/a/build.gradle",
                    "plugins { id 'jconv' }\norg.ex.Hide.on(project)\n",
                ),
            ],
            &["cp/a/build.gradle", "cp/build.gradle"],
        ),
        // Two builds that include the same one have nothing of each other.
        (
            vec![
                (
                    "x/settings.gradle",
                    "includeBuild '../cp'\nincludeBuild '../s'\n",
                ),
                ("y/settings.gradle", "includeBuild '../s'\n"),
                ("y/build.gradle", PLUG),
                ("s/settings.gradle", ""),
            ],
            &[],
        ),
        // Settings.
        (settings(keep(late)), &[]),
        (settings(keep(own)), sets),
        (settings(keep(own_names)), &[]),
        (settings(keep(own_pinned)), sets),
        (settings(keep(own_other)), &[]),
        (with(settings(keep(shared_set)), &[mid]), sets),
        (with(settings(both), &[("j/settings.gradle", SET)]), &[]),
        (
            with(settings(REG), &[("buildSrc/settings.gradle", SET)]),
            &["buildSrc/settings.gradle"],
        ),
        (
            with(
                settings(REG),
                &[
                    ("buildSrc/settings.gradle", "includeBuild 'k'\n"),
                    ("buildSrc/k/settings.gradle", SET),
                ],
            ),
            &["buildSrc/k/settings.gradle"],
        ),
        // A plugin of settings that is a script, and one that it applies.
        (
            vec![
                (set, applies_set),
                ("cp/src/main/groovy/convs.settings.gradle", SET_CALLS),
            ],
            sets,
        ),
        (
            vec![
                (set, applies_set),
                (
                    "cp/src/main/groovy/convs.settings.gradle",
                    "plugins { id 'more' }\n",
                ),
                ("cp/src/main/groovy/more.settings.gradle", SET_CALLS),
            ],
            sets,
        ),
        (settings(applies_set), &[]),
        // They give their classes to the projects too.
        (
            vec![
                (set, applies_set),
                ("build.gradle", "org.ex.Hide.on(project)\n"),
            ],
            ROOT,
        ),
        // The classes come with a plugin that can be of it, or by a
        // `buildscript` block.
        (
            vec![(set, REG), ("build.gradle", "org.ex.Hide.on(project)\n")],
            &[],
        ),
        (
            vec![
                (set, REG),
                (
                    "build.gradle",
                    "plugins { id 'org.other' version '1' }\norg.ex.Hide.on(project)\n",
                ),
            ],
            &[],
        ),
        (
            vec![
                (set, REG),
                (
                    "build.gradle",
                    "plugins { id 'conv' version '1' }\norg.ex.Hide.on(project)\n",
                ),
            ],
            ROOT,
        ),
        (
            vec![
                (set, REG),
                ("build.gradle", "plugins { id 'conv' apply false }\n"),
                ("a/build.gradle", "org.ex.Hide.on(project)\n"),
            ],
            &["a/build.gradle", "build.gradle"],
        ),
        (vec![(set, REG), ("build.gradle", CLASSPATH)], ROOT),
        // It makes plugins, whatever its script says.
        (
            vec![
                (set, REG),
                ("cp/build.gradle", "plugins { alias(libs.plugins.x) }\n"),
                ("build.gradle", CLASSPATH),
            ],
            &["build.gradle", "cp/build.gradle"],
        ),
        (
            vec![
                (set, REG),
                ("build.gradle.kts", "plugins { conv apply false }\nhide()\n"),
            ],
            &["build.gradle.kts"],
        ),
        // Gradle's own names are none of it.
        (
            vec![(set, REG), ("build.gradle", "plugins { id 'conv' }\n")],
            &[],
        ),
    ];
    let mut wrong = Vec::new();
    for (files, want) in &layouts {
        let found = run(files);
        if found != *want {
            wrong.push(format!("{files:?}: {found:?}, not {want:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A build of the logic takes a plain library from a build that is not looked
/// at, or a plugin is only there for its helper: a script that calls the
/// helper is noted.
#[test]
fn a_helper_beside_a_plugin_is_noted() {
    const HELPS: &str = "plugins { id 'conv' }\nHide.on(project)\n";
    let base = [
        ("base/settings.gradle", ""),
        (
            "base/build.gradle",
            "plugins { id 'java-library' }\ndependencies { implementation gradleApi() }\n",
        ),
    ];
    let library = |logic: &str, settings: &str, script: &str| {
        let (inner, build, conv) = (
            format!("{logic}/settings.gradle"),
            format!("{logic}/build.gradle"),
            format!("{logic}/src/main/groovy/conv.gradle"),
        );
        let class = format!("{logic}/src/main/java/A.java");
        let mut files = vec![
            ("settings.gradle", settings),
            (inner.as_str(), "includeBuild '../base'\n"),
            (build.as_str(), MAKES),
            (conv.as_str(), JAVA),
            (class.as_str(), PLAIN),
            ("build.gradle", script),
        ];
        files.extend(base);
        notes(&files, &[], &[])
    };
    assert_eq!(library("build-logic", LOGIC, HELPS), ROOT);
    assert_eq!(library("buildSrc", "", HELPS), ROOT);
    // `buildSrc` is there without a plugin.
    assert_eq!(library("buildSrc", "", "Hide.on(project)\n"), ROOT);
    let managed = "pluginManagement { includeBuild 'build-logic' }\n";
    assert_eq!(library("build-logic", managed, HELPS), ROOT);
    // A class of the logic can call it for itself.
    let own_class = [
        ("settings.gradle", LOGIC),
        ("build-logic/settings.gradle", "includeBuild '../base'\n"),
        (
            "build-logic/build.gradle",
            "plugins { alias(libs.plugins.x) }\n",
        ),
        ("build-logic/src/main/java/org/ex/Own.java", CLASS),
        ("build-logic/src/main/groovy/conv.gradle", JAVA),
        ("build.gradle", OWN),
    ];
    let own_class: Vec<_> = own_class.into_iter().chain(base).collect();
    // The alias, which no catalog has, is noted for itself.
    let both = ["build-logic/build.gradle", "build.gradle"];
    assert_eq!(notes(&own_class, &[], &[]), both);
    let in_src: Vec<_> = own_class
        .iter()
        .map(|(p, t)| (p.replace("build-logic/", "buildSrc/"), *t))
        .filter(|(p, _)| p != "settings.gradle")
        .collect();
    let in_src: Vec<_> = in_src.iter().map(|(p, t)| (p.as_str(), *t)).collect();
    let both = ["build.gradle", "buildSrc/build.gradle"];
    assert_eq!(notes(&in_src, &[], &[]), both);
    // So can one for settings, by a class or a script, and settings themselves.
    let settings = |plugin: &str, call: &str| {
        let script = format!(
            "pluginManagement {{ includeBuild 'build-logic' }}\nplugins {{ id '{plugin}' version '1' }}\n{call}"
        );
        let registers = "plugins { id 'java-gradle-plugin' }\ngradlePlugin { plugins { own { id = 'org.ex.own'; implementationClass = 'org.ex.Own' } } }\n";
        let mut files = vec![
            ("settings.gradle", script.as_str()),
            ("build-logic/settings.gradle", "includeBuild '../base'\n"),
            ("build-logic/build.gradle", registers),
            ("build-logic/src/main/java/org/ex/Own.java", CLASS),
            ("build-logic/src/main/groovy/set.settings.gradle", ""),
        ];
        files.extend(base);
        notes(&files, &[], &[])
    };
    assert_eq!(settings("org.ex.own", ""), ["settings.gradle"]);
    let calls = "Hide.on(settings)\n";
    assert_eq!(settings("set", calls), ["settings.gradle"]);
    assert!(settings("set", "").is_empty());
    assert!(settings("org.other", calls).is_empty());
    // A build that is no logic hands on nothing.
    let beside = [
        (
            "settings.gradle",
            "includeBuild 'build-logic'\nincludeBuild 'j'\n",
        ),
        ("build-logic/build.gradle", MAKES),
        ("build-logic/src/main/groovy/conv.gradle", JAVA),
        ("build-logic/src/main/java/A.java", PLAIN),
        ("j/settings.gradle", "includeBuild '../base'\n"),
        ("j/build.gradle", JAVA),
        ("build.gradle", HELPS),
    ];
    let beside: Vec<_> = beside.into_iter().chain(base).collect();
    assert!(notes(&beside, &[], &[]).is_empty());
    // The scripts of the logic itself do not have it.
    let uses = "plugins { id 'conv' }\n";
    assert!(library("build-logic", LOGIC, uses).is_empty());
    assert!(library("build-logic", LOGIC, "Hide.on(project)\n").is_empty());
    // A library that no logic uses.
    let mut plain = vec![
        ("settings.gradle", "includeBuild 'base'\n"),
        (
            "build.gradle",
            "plugins { id 'org.other' version '1' }\nHide.on(project)\n",
        ),
    ];
    plain.extend(base);
    assert!(notes(&plain, &[], &[]).is_empty());

    // A plugin that is a class.
    const REGISTERS: &str = "plugins { id 'java-gradle-plugin' }\ngradlePlugin { plugins { own { id = 'org.ex.own'; implementationClass = 'org.ex.Own' } } }\n";
    let run = |root: &str, more: &[(&str, &str)]| {
        let mut files = vec![
            ("settings.gradle", "includeBuild 'tools'\ninclude 'a'\n"),
            ("tools/settings.gradle", ""),
            ("tools/build.gradle", REGISTERS),
            ("build.gradle", root),
        ];
        files.retain(|f| !more.iter().any(|m| m.0 == f.0));
        files.extend(more);
        notes(&files, &[], &[])
    };
    let off = "plugins { id 'org.ex.own' apply false }\n";
    let calls = "Hide.on(project)\n";
    assert_eq!(run(&format!("{off}{calls}"), &[]), ROOT);
    let pinned = "plugins { id 'org.ex.own' version '3' apply false }\n";
    assert_eq!(run(&format!("{pinned}{calls}"), &[]), ROOT);
    assert_eq!(
        run(off, &[("a/build.gradle", calls)]),
        ["a/build.gradle", "build.gradle"]
    );
    assert!(run(off, &[("a/build.gradle", JAVA)]).is_empty());
    // Settings, and an id that is computed.
    let set = [(
        "settings.gradle",
        "pluginManagement { includeBuild 'tools' }\nplugins { id 'org.ex.own' apply false }\nHide.on(settings)\n",
    )];
    assert_eq!(run(JAVA, &set), ["settings.gradle"]);
    let computed = [(
        "tools/build.gradle",
        "plugins { id 'java-gradle-plugin' }\ngradlePlugin { plugins { own { id = pid; implementationClass = 'org.ex.Own' } } }\n",
    )];
    let any = "plugins { id 'org.any' version '3' apply false }\nHide.on(project)\n";
    assert_eq!(run(any, &computed), ROOT);
    let other = "plugins { id 'org.other' version '3' apply false }\n";
    assert!(run(&format!("{other}{calls}"), &[]).is_empty());
}

/// `it` is another project in a closure over projects.
#[test]
fn a_project_that_a_closure_is_given_can_be_handed_on() {
    let run = |script: &str, away: bool| {
        let files = [
            ("buildSrc/build.gradle", MAKES),
            ("build.gradle", script),
            ("a/build.gradle", JAVA),
        ];
        let links = ["buildSrc/src".to_string()];
        !notes(&files, if away { &links } else { &[] }, &[]).is_empty()
    };
    for script in [
        "subprojects { Files.add(it) }",
        "subprojects { Files.add it }",
        "subprojects { Files.put('x', files('y'), it) }",
        "subprojects { Files.add(delegate) }",
        "subprojects { p -> Files.add(p) }",
        "subprojects.each { Files.add(it) }",
        "allprojects { if (x) { Files.add(it) } }\ndef x = 1",
        "subprojects { afterEvaluate { Files.add(it) } }",
        "subprojects { p -> tasks.all { Files.add(p) } }",
        "configure(subprojects) { Files.put(it, 'x') }",
        "childProjects.values().each { Files.add(it) }",
        "configure(rootProject) { Files.add(it) }",
        "rootProject.configure(rootProject) { p -> Files.add(p) }",
        "Helper.configure(rootProject) { }",
        "Files.configure(rootProject) { }",
    ] {
        assert!(run(script, true), "{script}");
        assert!(!run(script, false), "{script}");
    }
    for script in [
        "subprojects { println it }",
        "subprojects { println(it.name) }",
        "subprojects { Files.exists(it.file('x')) }",
        "subprojects { evaluationDependsOn(it.path) }",
        "subprojects { tasks.all { Files.exists(it) } }",
        "subprojects { ['a'].each { Files.exists(it) } }",
        "['a'].each { Files.exists(it) }",
        "subprojects { String.format('x', it) }",
        "configure(rootProject) { apply plugin: 'java' }",
        "configure(rootProject) { println it }",
        "project.configure(rootProject) { version = '1' }",
        "configure(project) { version = '1' }",
        "configure(project(':a')) { version = '1' }",
    ] {
        assert!(!run(script, true), "{script}");
    }
}

/// A variable `id` registers no plugin: with one that is computed every plugin
/// with a version could be of this repository.
#[test]
fn a_variable_named_id_is_no_plugin() {
    let run = |line: &str| {
        let script = format!("names.each {{ n ->\n{line}\n}}\n");
        let files = [
            ("settings.gradle", "includeBuild '../x'\ninclude 'a'\n"),
            ("build.gradle", PINNED),
            ("a/build.gradle", script.as_str()),
        ];
        !notes(&files, &[], &[]).is_empty()
    };
    for line in [
        "def id = n.id",
        "String id = n.id",
        "val id = n.id",
        "if (id == n) println(n)",
        "assert id == n",
    ] {
        assert!(!run(line), "{line}");
    }
    assert!(run("id = n.id"));
    assert!(run("if (n) println(n) else id = n.id"));
}

/// A plugin that is away can add to every project of the build that applies
/// it, and to none of another one.
#[test]
fn a_plugin_that_is_away_can_add_to_every_project() {
    let settings = "include 'a', 'b'\nproject(':c').projectDir = file('ext/c')\n";
    let projects = [
        ("settings.gradle", settings),
        ("buildSrc/build.gradle", MAKES),
        ("b/build.gradle", JAVA),
        ("ext/c/build.gradle", JAVA),
        ("alone/settings.gradle", ""),
        ("alone/build.gradle", JAVA),
    ];
    let away = ["buildSrc/src".to_string()];
    let run = |more: &[(&str, &str)]| {
        let files: Vec<(&str, &str)> = projects.iter().chain(more).copied().collect();
        notes(&files, &away, &[])
    };
    let all = ["a/build.gradle", "b/build.gradle", "ext/c/build.gradle"];
    assert_eq!(run(&[("a/build.gradle", OWN)]), all);
    let applied = [
        ("a/build.gradle", "apply from: 'x.gradle'\n"),
        ("a/x.gradle", OWN),
    ];
    assert_eq!(run(&applied), all);
    // The note of the root script counts for all.
    assert_eq!(run(&[("build.gradle", OWN)]), ROOT);
    assert!(run(&[("a/build.gradle", JAVA)]).is_empty());
}

/// Gradle ignores the version of a plugin that an included build has, so one
/// with an id that is not known can be any.
#[test]
fn a_version_says_nothing_where_an_id_is_computed() {
    const COMPUTED: &str = "gradlePlugin { plugins { names.each { n -> create(n) { id = \"org.ex.$n\"; implementationClass = 'org.ex.Own' } } } }\n";
    const PROPERTY: &str =
        "gradlePlugin { plugins { own { id = pid; implementationClass = 'org.ex.Own' } } }\n";
    const KNOWN: &str = "gradlePlugin { plugins { own { id = 'org.ex.other'; implementationClass = 'org.ex.Own' } } }\n";
    const ADDS: &str = "class Own implements Plugin<Project> { public void apply(Project p) { p.getDependencies().add(\"api\", \"g:a:1\"); } }\n";
    const QUIET: &str =
        "class Own implements Plugin<Project> { public void apply(Project p) {} }\n";
    let run = |dir: &str, registers: &str, class: &str, files: &[(&str, &str)]| {
        let (build, own) = (
            format!("{dir}/build.gradle"),
            format!("{dir}/src/main/java/Own.java"),
        );
        let mut all = vec![(build.as_str(), registers), (own.as_str(), class)];
        all.extend(files);
        notes(&all, &[], &[])
    };
    let pinned = [("settings.gradle", LOGIC), ("build.gradle", PINNED)];
    let alias = [
        ("settings.gradle", LOGIC),
        ("build.gradle", ALIAS),
        (
            "gradle/libs.versions.toml",
            "[plugins]\nown = \"org.ex.own:1.0\"\n",
        ),
    ];
    for registers in [COMPUTED, PROPERTY] {
        assert_eq!(run("build-logic", registers, ADDS, &pinned), ROOT);
        assert_eq!(run("build-logic", registers, ADDS, &alias), ROOT);
        assert!(run("build-logic", registers, QUIET, &pinned).is_empty());
        // Gradle refuses a version for a plugin of `buildSrc`.
        assert!(run("buildSrc", registers, ADDS, &pinned[1..]).is_empty());
        assert_eq!(
            run("buildSrc", registers, ADDS, &[("build.gradle", OWN)]),
            ROOT
        );
    }
    assert!(run("build-logic", KNOWN, ADDS, &pinned).is_empty());
}

/// The sources of `buildSrc` are there, in a folder that is not read.
#[test]
fn sources_in_another_folder_are_noted() {
    let run = |sets: &str, script: &str| {
        let logic = format!("plugins {{ id 'groovy-gradle-plugin' }}\n{sets}\n");
        let plugin = "dependencies { api 'g:a:1' }\n";
        let files = [
            ("build.gradle", script),
            ("buildSrc/build.gradle", logic.as_str()),
            ("buildSrc/plugins/org.ex.own.gradle", plugin),
        ];
        notes(&files, &[], &[])
    };
    for sets in [
        "sourceSets { main { groovy { srcDirs 'plugins' } } }",
        "sourceSets.main.groovy.srcDirs = ['plugins']",
        "sourceSets { main { groovy { srcDir('src/main/groovy'); srcDir('plugins') } } }",
        "sourceSets { main { groovy { srcDir folder } } }",
        "sourceSets.main.groovy.setSrcDirs(\n['plugins'])",
        "sourceSets.main.groovy.srcDirs += 'plugins'",
        // More than an empty list.
        "sourceSets.main.groovy.srcDirs = [] + x",
        "sourceSets.main.groovy.srcDirs = [].plus('plugins')",
        "sourceSets.main.groovy.srcDirs = []\n.plus('plugins')",
        "sourceSets.main.groovy.setSrcDirs([] + x)",
        "sourceSets.main.groovy.srcDirs = [[]]",
        "sourceSets.main.groovy.srcDir file('plugins')",
        "sourceSets { extra { groovy.srcDir 'plugins' } }",
        "if (isTest) { sourceSets { main { groovy.srcDir 'plugins' } } }",
    ] {
        assert_eq!(run(sets, OWN), ROOT, "{sets}");
        assert!(run(sets, JAVA).is_empty(), "{sets}");
    }
    // Whatever makes the plugins, in `buildSrc` and in an included build.
    let run_in = |dir: &str, script: &str, build: &str| {
        let build = format!("{dir}/{build}");
        let files = [
            ("settings.gradle", LOGIC),
            ("build.gradle", PINNED),
            (build.as_str(), script),
        ];
        notes(&files, &[], &[])
    };
    for (makes, build) in [
        ("plugins { id 'groovy-gradle-plugin' }", "build.gradle"),
        ("plugins { id 'java-gradle-plugin' }", "build.gradle"),
        ("plugins { `kotlin-dsl` }", "build.gradle.kts"),
        (
            "dependencies { implementation gradleApi() }",
            "build.gradle",
        ),
    ] {
        let script = format!("{makes}\nsourceSets.main.java.srcDir(\"plugins\")\n");
        assert_eq!(run_in("build-logic", &script, build), ROOT, "{makes}");
    }
    let plain = "plugins { id 'groovy' }\nsourceSets.main.groovy.srcDir('plugins')\n";
    assert!(run_in("build-logic", plain, "build.gradle").is_empty());
    let own = [("build.gradle", OWN), ("buildSrc/build.gradle", plain)];
    assert_eq!(notes(&own, &[], &[]), ROOT);
    for sets in [
        "",
        "sourceSets { main { groovy { srcDirs 'src/main/groovy', 'src/main/java' } } }",
        "sourceSets { test { groovy { srcDirs 'plugins' } } }",
        // No folder is no other one.
        "sourceSets { main { java { srcDirs = [] } } }",
        "sourceSets.main.java.srcDirs = []",
        "sourceSets.main.java.srcDirs = []\nprintln 'x'",
        "sourceSets.main.java.srcDirs = []; println 'x'",
        "sourceSets.main.java.setSrcDirs([])",
        "sourceSets { main { java { srcDirs = files() } } }",
        "sourceSets { integrationTest { java.srcDir file('src/it/java') } }",
        "sourceSets { create('integrationTest') { java { srcDir file('src/it/java') } } }",
        "sourceSets.integrationTest.java.srcDir file('src/it/java')",
        "println sourceSets.main.java.srcDirs.first()",
        "inputs.files(sourceSets.main.java.srcDirs)",
        "if (sourceSets.main.java.srcDirs == x) println 'x'",
    ] {
        assert!(run(sets, OWN).is_empty(), "{sets}");
    }
}

/// The settings of the logic say where all of it is, or everything counts.
#[test]
fn settings_that_are_not_read_for_certain_take_every_link() {
    let run_with = |settings: &str, away: &str| {
        let files = [
            ("settings.gradle", LOGIC),
            ("build.gradle", OWN),
            ("build-logic/a/src/main/java/A.java", PLAIN),
            ("build-logic/settings.gradle", settings),
        ];
        let of = notes(&files, &[away.to_string()], &[]);
        of.iter().any(|p| p == "build.gradle")
    };
    let run = |settings: &str| run_with(settings, "ext/x");
    for settings in [
        "includeFlat 'a', \"$n\"\n",
        "includeFlat(names)\n",
        "project(':a').projectDir = folder\n",
        "project(':a').projectDir = new File(other, 'a')\n",
        "findProject(':a')?.projectDir = file('a')\n",
        "rootProject.children.each { it.projectDir = file(it.name) }\n",
        "apply from: 'gone.gradle'\n",
    ] {
        assert!(run(settings), "{settings}");
    }
    for settings in [
        "include 'a'\nincludeFlat 'b', 'c'\n",
        "include 'a'\nproject(':a').projectDir = new File(settingsDir, '../a')\n",
        "include 'a'\nproject(':a').projectDir = file(\"$rootDir/../a\")\n",
        "['a', 'b'].each { n ->\n  include n\n  project(\":$n\").projectDir = file(\"m/$n\")\n}\n",
        "if (rootProject.projectDir == x) println rootProject.projectDir\n",
    ] {
        assert!(!run(settings), "{settings}");
    }
    // Only what can be a folder of a build.
    let (names, places) = ("includes.each { include it }\n", "includeFlat(names)\n");
    for (settings, away, want) in [
        (names, "build-logic/x", true),
        (names, "x", true),
        (names, "build-logic/.idea/x", false),
        (names, "build-logic/README.md", false),
        (places, "x", true),
        (places, ".claude/skills", false),
        (places, "docs/README.md", false),
    ] {
        assert_eq!(run_with(settings, away), want, "{settings} {away}");
    }
}

/// A folder with a `buildSrc` can be a build of its own, and all the same a
/// project of the one around it.
#[test]
fn a_project_with_a_build_src_stays_in_its_build() {
    let files = [
        ("settings.gradle", "includeBuild 'build-logic'\n"),
        ("build-logic/a/src/main/java/A.java", PLAIN),
        ("x/build.gradle", PINNED),
    ];
    let away = ["build-logic/src", "x/buildSrc"].map(str::to_string);
    assert_eq!(notes(&files, &away, &[]), ["x/build.gradle"]);
    assert!(notes(&files, &away[1..], &[]).is_empty());
}

/// A path is looked at once, not once for each folder above it.
#[test]
fn the_work_grows_with_the_size_of_the_paths() {
    type Make = fn(usize, usize) -> (Vec<(String, String)>, Vec<String>);
    let shapes: [(&str, Make); 8] = [
        ("links in the logic", |n, d| {
            let link = |i| format!("buildSrc/{i}/{}src/main", "ab/".repeat(d));
            (vec![], (0..n).map(link).collect())
        }),
        ("builds in deep folders", |n, d| {
            let link = |i| format!("{}{i}/buildSrc", "ab/".repeat(d));
            (vec![], (0..n).map(link).collect())
        }),
        ("projects that settings name", |n, d| {
            let one = |i| format!("include '{}x{i}'\n", "ab:".repeat(d));
            let settings = (0..n).map(one).collect();
            (vec![("settings.gradle".into(), settings)], vec!["y".into()])
        }),
        ("builds that share a project", |n, _| {
            let place = "include 'a'\nproject(':a').projectDir = file('../a')\n";
            let builds = (0..n).map(|i| (format!("b{i}/settings.gradle"), place.into()));
            let scripts = (0..n).map(|i| (format!("a/{i}/build.gradle"), OWN.into()));
            (builds.chain(scripts).collect(), vec!["a/src".into()])
        }),
        ("builds that include each other", |n, _| {
            let all = |i| {
                let next = format!("includeBuild '../b{}'\nincludeBuild '../b0'\n", (i + 1) % n);
                (format!("b{i}/settings.gradle"), next)
            };
            let scripts = (0..n).map(|i| (format!("b{i}/build.gradle"), OWN.into()));
            let files = (0..n).map(all).chain(scripts).collect();
            (files, vec!["b1/src".into()])
        }),
        ("names of long Kotlin scripts", |n, d| {
            let args = "file(\"x\"), ".repeat(d);
            let line = format!("files({args}\"${{listOf(\"a\") + \"b\"}}\")\n");
            let deep = format!("{}{}\n", "listOf(".repeat(d), ")".repeat(d));
            let chain = format!(
                "a.srcDir(\"src/main\"){}\n",
                ".srcDir(\"src/main\")".repeat(d)
            );
            let script = format!(
                "val a = files()\n{}",
                (line + &deep + &chain).repeat(n / 10)
            );
            let files = vec![("build.gradle.kts".into(), script)];
            (files, vec!["buildSrc/src".into()])
        }),
        ("scripts that apply each other", |n, _| {
            let one = |i| {
                (
                    format!("s{i}.gradle"),
                    format!("apply from: 's{}.gradle'\n", (i + 1) % n),
                )
            };
            let all = (0..n).map(one).chain([("s0.gradle".into(), OWN.into())]);
            (all.collect(), vec!["buildSrc/src".into()])
        }),
        ("builds that share one which is not looked at", |n, _| {
            let of = |i| {
                let include = "includeBuild '../logic'\n".to_string();
                [
                    (format!("b{i}/settings.gradle"), include),
                    (format!("b{i}/build.gradle"), CALLS.into()),
                ]
            };
            let logic = [
                ("logic/build.gradle", MAKES),
                ("logic/src/main/groovy/c.gradle", JAVA),
            ];
            let logic = logic.map(|(p, t)| (p.to_string(), t.to_string()));
            (
                (0..n).flat_map(of).chain(logic).collect(),
                vec!["docs".into()],
            )
        }),
    ];
    for (what, make) in shapes {
        let steps = |n: usize, d: usize| {
            let (files, links) = make(n, d);
            let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (&**p, &**t)).collect();
            crate::work::steps_of(|| {
                notes(&files, &links, &[]);
            })
        };
        let one = steps(100, 100);
        println!("{what}: {one} {} {}", steps(200, 100), steps(100, 200));
        assert!(one > 400, "{what}: {one}");
        for (n, d) in [(200, 100), (100, 200)] {
            let two = steps(n, d);
            assert!(two < one * 5 / 2, "{what} {n} {d}: {one} {two}");
        }
    }
}

/// `buildSrc` and an included build are builds of their own, also without
/// settings: what the root script does for its projects is none of theirs,
/// nor is a version that it gives a plugin. They have the plugins of the
/// builds that are included beside them.
#[test]
fn a_build_without_settings_is_not_one_of_the_projects_around_it() {
    let run = |files: &[(&str, &str)], away: &str| {
        let away: Vec<String> = [away]
            .iter()
            .filter(|a| !a.is_empty())
            .map(|a| a.to_string())
            .collect();
        notes(files, &away, &[])
    };
    let both = "includeBuild 'build-logic'\nincludeBuild 'other'\ninclude 'a'\n";
    let base = [
        ("settings.gradle", both),
        ("build-logic/build.gradle", MAKES),
        ("a/build.gradle", JAVA),
    ];
    let with = |more: &[(&'static str, &'static str)]| -> Vec<(&'static str, &'static str)> {
        base.iter().chain(more).copied().collect()
    };
    // A plugin that one project applies can add to all of its build only.
    let one = with(&[
        ("a/build.gradle", OWN),
        ("other/build.gradle", JAVA),
        ("b/build.gradle", JAVA),
    ]);
    let one: Vec<_> = one
        .into_iter()
        .filter(|f| *f != ("a/build.gradle", JAVA))
        .collect();
    assert_eq!(
        run(&one, "build-logic/src"),
        ["a/build.gradle", "b/build.gradle"]
    );
    // The other build applies it.
    let other = with(&[("other/build.gradle", OWN)]);
    assert_eq!(run(&other, "build-logic/src"), ["other/build.gradle"]);
    // The same where the class is read.
    let read = with(&[
        ("other/build.gradle", OWN),
        (
            "build-logic/build.gradle",
            "plugins { id 'java-gradle-plugin' }\ngradlePlugin { plugins { own { id = 'org.ex.own'; implementationClass = 'org.ex.Own' } } }\n",
        ),
        (
            "build-logic/src/main/java/org/ex/Own.java",
            "class Own implements Plugin<Project> { public void apply(Project p) { p.getDependencies().add(\"api\", \"g:a:1\"); } }\n",
        ),
    ]);
    let read: Vec<_> = read
        .into_iter()
        .filter(|f| *f != ("build-logic/build.gradle", MAKES))
        .collect();
    assert_eq!(run(&read, ""), ["other/build.gradle"]);
}

/// A project is looked for in every folder that the statements of the settings
/// give it, in their order.
#[test]
fn a_project_is_away_in_any_folder_that_it_can_have() {
    let run = |settings: &str, away: &str| {
        let files = [("settings.gradle", settings), ("build.gradle", JAVA)];
        !notes(&files, &[], &[away.to_string()]).is_empty()
    };
    let gated = "include 'a'\nif (x) project(':a').projectDir = file('m')\n";
    let loops =
        "['a', 'b'].each { n ->\n  include n\n  project(\":$n\").projectDir = file(\"m/$n\")\n}\n";
    let moved = "include 'a:b'\nproject(':a').projectDir = file('m')\n";
    let below = "include 'a'\nproject(':a').projectDir = file('m')\ninclude 'a:b'\n";
    for (settings, away, want) in [
        ("['a', 'b'].each { include it }\n", "b", true),
        ("['a', 'b'].each { include it }\n", "c", false),
        (gated, "a", true),
        (gated, "m", true),
        (gated, "b", false),
        // A child keeps the folder that it got when it was included.
        (moved, "m", true),
        (moved, "a/b", true),
        (moved, "m/b", false),
        (loops, "m/b", true),
        (loops, "m/c", false),
        (below, "m/b", true),
        (below, "a/b", false),
    ] {
        assert_eq!(run(settings, away), want, "{settings} {away}");
    }
}

/// Of a build whose folder is not in the repository nothing is known, so a
/// helper that comes with a plugin of it is noted, applied or not.
#[test]
fn a_helper_of_a_build_that_is_not_there_is_noted() {
    let run = |settings: &str, script: &str, more: &[(&str, &str)]| {
        let mut files = vec![("settings.gradle", settings), ("build.gradle", script)];
        files.extend(more);
        notes(&files, &[], &[])
    };
    let off = "plugins { id 'org.ex.own' apply false }\n";
    let calls = "Hide.on(project)\n";
    let both = format!("{off}{calls}");
    let gone = ["includeBuild 'gone'\n", "includeBuild '../gone'\n"];
    for settings in gone {
        assert_eq!(run(settings, &both, &[]), ROOT, "{settings}");
        // In another script than the one with the plugin.
        assert_eq!(
            run(settings, off, &[("a/build.gradle", calls)]),
            ["a/build.gradle", "build.gradle"],
            "{settings}"
        );
        // Without a call, without a plugin, and with one from elsewhere.
        assert!(run(settings, off, &[]).is_empty(), "{settings}");
        assert!(run(settings, calls, &[]).is_empty(), "{settings}");
        let other = "plugins { id 'org.other' version '3' apply false }\n";
        assert!(run(settings, &format!("{other}{calls}"), &[]).is_empty());
        // For the settings, only what `pluginManagement` includes.
        let of_settings = "plugins { id 'org.ex.own' apply false }\nHide.on(settings)\n";
        let managed = format!("pluginManagement {{ {settings} }}\n{of_settings}");
        assert_eq!(run(&managed, JAVA, &[]), ["settings.gradle"], "{settings}");
        assert!(run(&format!("{of_settings}{settings}"), JAVA, &[]).is_empty());
        // Logic that is read takes it as a library.
        let logic = [
            ("build-logic/settings.gradle", settings),
            ("build-logic/build.gradle", MAKES),
            ("build-logic/src/main/groovy/conv.gradle", JAVA),
            ("build-logic/src/main/java/A.java", PLAIN),
        ];
        let helps = "plugins { id 'conv' }\nHide.on(project)\n";
        assert_eq!(run(LOGIC, helps, &logic), ROOT, "{settings}");
        // And so can a class of that logic, which needs no call here.
        let mut class = logic.to_vec();
        class.push(("build-logic/src/main/java/org/ex/Own.java", CLASS));
        let alias = "plugins { id 'org.ex.own' }\n";
        assert_eq!(run(LOGIC, alias, &class), ROOT, "{settings}");
    }
    // A build that includes none of them has none.
    let own = [("x/settings.gradle", gone[1]), ("x/build.gradle", JAVA)];
    assert!(run("", &both, &own).is_empty());
}

/// A link that has nothing to do with the logic counts only where a script
/// makes folders of sources that are not known, not where it reads the usual
/// ones.
#[test]
fn a_script_that_reads_its_sources_is_whole() {
    let run = |file: &str, script: &str| {
        let path = format!("buildSrc/{file}");
        let files = [
            (path.as_str(), script),
            ("buildSrc/src/main/java/A.java", PLAIN),
            ("build.gradle", OWN),
        ];
        !notes(&files, &["website/themes/x".to_string()], &[]).is_empty()
    };
    for script in [
        "sourceSets.test.runtimeClasspath",
        "println sourceSets.main.output.classesDirs.asPath",
        "println sourceSets['test'].runtimeClasspath",
        "println project.sourceSets.main.allSource",
        "println sourceSets.getByName('main').output",
        "sourceSets { main { java.srcDir 'src/main/gen' } }",
        "sourceSets { test { java.srcDir 'x' }\nintegrationTest { java.srcDir 'src/it' } }",
        "sourceSets { create('integrationTest') { java { srcDir 'src/it' } } }",
        "sourceSets.create('functionalTest')",
        "sourceSets { named('main') { resources.srcDir 'src/main/x' } }",
        "sourceSets.all { println it.name }",
        "sourceSets { }",
    ] {
        assert!(!run("build.gradle", script), "{script}");
    }
    for script in [
        "sourceSets { extra }",
        "sourceSets { main { }\nextra { } }",
        "sourceSets { create('extra') }",
        "sourceSets.create('extra')",
        "sourceSets.register(name)",
        "sourceSets.extra.output",
        "sourceSets[n].output",
        "sourceSets { names.each { create(it) } }",
        "sourceSets { \"$n\" { } }",
        "add(sourceSets)",
        "def s = sourceSets\ns.create('extra')",
        "sourceSets { test { }\nall { create('extra') } }",
    ] {
        assert!(run("build.gradle", script), "{script}");
    }
    for script in [
        "val go = tasks.register<JavaExec>(\"go\") { classpath = sourceSets.test.get().runtimeClasspath }",
        "tasks.jar { from(sourceSets.main.get().output) }",
        "tasks.jar { from(sourceSets[\"main\"].output) }",
        "tasks.jar { from(sourceSets.named(\"main\").map { it.output }) }",
        "sourceSets { val functionalTest by creating { } }",
        "val functionalTest by sourceSets.creating",
    ] {
        assert!(!run("build.gradle.kts", script), "{script}");
    }
    for script in [
        "sourceSets { val extra by creating { } }",
        "val extra by sourceSets.creating",
        "val extra by sourceSets.registering { }",
    ] {
        assert!(run("build.gradle.kts", script), "{script}");
    }
}

/// A build that has only plugins for settings, which are scripts, is read: it
/// is no library with something in it that is not known.
#[test]
fn a_build_of_settings_plugins_is_read() {
    let settings = "pluginManagement { includeBuild 'build-logic' }\n";
    let run = |more: &[(&str, &str)]| {
        let mut files = vec![
            ("settings.gradle", settings),
            ("build.gradle", OWN),
            ("build-logic/settings.gradle", "includeBuild 'settings'\n"),
            ("build-logic/build.gradle", MAKES),
            ("build-logic/src/main/groovy/org.ex.own.gradle", JAVA),
            ("build-logic/settings/settings.gradle", ""),
            ("build-logic/settings/build.gradle", MAKES),
        ];
        files.extend(more);
        notes(&files, &[], &[])
    };
    let script = "build-logic/settings/src/main/groovy/repositories.settings.gradle";
    assert!(run(&[(script, "")]).is_empty());
    let calls = [
        (script, ""),
        (
            "a/build.gradle",
            "plugins { id 'org.ex.own' }\nHide.on(project)\n",
        ),
    ];
    assert!(run(&calls).is_empty());
    // Without a script nothing says what it has.
    assert_eq!(run(&calls[1..]), ["a/build.gradle", "build.gradle"]);
}
