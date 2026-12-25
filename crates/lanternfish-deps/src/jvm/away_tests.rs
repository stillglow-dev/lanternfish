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
    ("build-logic/settings.gradle", "includeBuild '../base'\n"),
    ("build-logic/build.gradle", MAKES),
    ("build-logic/src/main/java/org/ex/Own.java", CLASS),
    ("base/settings.gradle", ""),
    ("base/build.gradle", MAKES),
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
    (INC, &[("build.gradle", CALLS)], "build-logic/src", ROOT),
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
        ROOT,
    ),
    // A build that an included one includes, one beside it, and `buildSrc`.
    (NESTED, &[("build.gradle", PINNED)], "base/src", ROOT),
    (NESTED, &[("build.gradle", OWN)], "base", ROOT),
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
        &["build.gradle", "settings.gradle"],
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
    // Sources of tests.
    (
        &[(
            "buildSrc/build.gradle",
            "plugins { id 'groovy-gradle-plugin' }\nsourceSets { test { java { srcDirs 'more' } } }\n",
        )],
        &[("build.gradle", OWN)],
        "docs",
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
    let open = open.filter(|d| d.message.starts_with(not_in_full::PREFIX));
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
        // Only what is away makes the difference.
        let before = notes(&files, &[], &[]);
        if !want.is_empty() && before.len() >= want.len() {
            wrong.push(format!("{files:?} without {away:?}: {before:?}"));
        }
        all += want.len();
        let (link, submodule) = (notes(&files, &away, &[]), notes(&files, &[], &away));
        if link != *want || submodule != *want {
            wrong.push(format!(
                "{away:?} of {files:?}: {link:?} {submodule:?}, not {want:?}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // A stored graph is only rebuilt under another version. Who changes what
    // is noted raises it, and then writes both numbers here.
    assert_eq!((crate::facts::RESOLVER_VERSION, all), ("19", 62));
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
    ] {
        assert_eq!(run(sets, OWN), ROOT, "{sets}");
        assert!(run(sets, JAVA).is_empty(), "{sets}");
    }
    for sets in [
        "",
        "sourceSets { main { groovy { srcDirs 'src/main/groovy', 'src/main/java' } } }",
        "sourceSets { test { groovy { srcDirs 'plugins' } } }",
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
        "if (rootProject.projectDir == x) println rootProject.projectDir\n",
    ] {
        assert!(!run(settings), "{settings}");
    }
    // Only what can be a folder of a build.
    let (names, places) = ("includes.each { include it }\n", "includeFlat(names)\n");
    for (settings, away, want) in [
        (names, "build-logic/x", true),
        (names, "x", false),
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
    let shapes: [(&str, Make); 5] = [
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
