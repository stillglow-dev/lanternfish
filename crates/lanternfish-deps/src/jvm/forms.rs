//! Gradle scripts put together from the forms a declaration can have: the
//! declaration itself, what is around it in a `dependencies` block, how the
//! block is reached, what is around that, and the file it is in; in Groovy
//! and in Kotlin.
//!
//! Every script declares `org.ex:left` for the project `svc`. Either the
//! project has the row, or a file that counts for it is noted as not read in
//! full ([`super::gradle::rule`]). No script may do neither.

use super::tests::parse_all;
use crate::model::{Resolution, not_in_full};
use crate::parser::dirname;

/// `(text, Groovy, Kotlin)`.
type Form = (&'static str, bool, bool);

/// Statements of a `dependencies` block.
const DECLARED: &[Form] = &[
    ("implementation 'org.ex:left:1'", true, false),
    ("implementation(\"org.ex:left:1\")", true, true),
    (
        "implementation(\n        \"org.ex:left:1\"\n    )",
        true,
        true,
    ),
    (
        "implementation group: 'org.ex', name: 'left', version: '1'",
        true,
        false,
    ),
    (
        "implementation(group = \"org.ex\", name = \"left\")",
        false,
        true,
    ),
    (
        "implementation 'org.ex:other:1', 'org.ex:left:1'",
        true,
        false,
    ),
    (
        "implementation(\"org.ex:left:1\") { exclude(\"a\", \"b\") }",
        false,
        true,
    ),
    (
        "implementation('org.ex:left:1') { transitive = false }",
        true,
        false,
    ),
    ("implementation(platform(\"org.ex:left:1\"))", true, true),
    ("implementation /org.ex:left:1/", true, false),
    ("implementation \"org.ex:${LEFT}:1\"", true, false),
    ("implementation(\"org.ex:$LEFT:1\")", false, true),
    ("implementation LEFT_DEP", true, false),
    ("implementation(LEFT_DEP)", true, true),
    ("\"implementation\"(\"org.ex:left:1\")", true, true),
    ("\"${CONF}\"(\"org.ex:left:1\")", true, true),
    ("\"$CONF\" 'org.ex:left:1'", true, false),
    ("add(\"implementation\", \"org.ex:left:1\")", true, true),
    ("add CONF, 'org.ex:left:1'", true, false),
    ("add(CONF, create(\"org.ex:left:1\"))", true, true),
    ("own(\"org.ex:left:1\")", true, true),
    ("own 'org.ex:left:1'", true, false),
    ("configurations[\"own\"](\"org.ex:left:1\")", false, true),
    (
        "configurations.getByName(\"own\")(\"org.ex:left:1\")",
        false,
        true,
    ),
    (
        "project.dependencies.add(\"own\", \"org.ex:left:1\")",
        true,
        true,
    ),
    (
        "invokeMethod('implementation', 'org.ex:left:1')",
        true,
        false,
    ),
    (
        "implementation(dependencies.create(\"org.ex:left:1\"))",
        true,
        true,
    ),
    ("addLeft()", true, true),
    ("addLeft(this)", true, true),
    ("Left.add(this)", true, true),
];

/// What can be around a statement of the block; `@` stands for it.
const AROUND: &[Form] = &[
    ("@", true, true),
    ("if (x) {\n        @\n    }", true, true),
    ("if (x) @", true, true),
    ("if (x) { println(1) } else @", true, true),
    ("if (x) { println(1) } else { @ }", true, true),
    ("[1].each { @ }", true, false),
    ("[1].each {\n        @\n    }", true, false),
    ("[1].each { d -> @ }", true, false),
    ("[1].each { d ->\n        @\n    }", true, false),
    ("listOf(1).forEach { d -> @ }", false, true),
    ("listOf(1).forEach {\n        @\n    }", false, true),
    ("listOf(1).onEach { d -> @ }", false, true),
    ("listOf(1).map {\n        @\n    }", false, true),
    ("[1].collect { d -> @ }", true, false),
    ("[1].collect {\n        @\n    }", true, false),
    ("for (d in [1]) @", true, false),
    ("for (d in [1]) {\n        @\n    }", true, false),
    ("for (d in listOf(1)) @", false, true),
    ("for (d in listOf(1)) { @ }", false, true),
    ("while (next()) @", true, true),
    ("when (x) { 1 -> @ }", false, true),
    ("when (x) {\n        1 -> { @ }\n    }", false, true),
    ("switch (x) { case 1: @ }", true, false),
    (
        "switch (x) {\n        case 1:\n            @\n            break\n    }",
        true,
        false,
    ),
    ("try { @ } catch (Exception e) { }", true, false),
    ("with(this) { @ }", false, true),
    ("run { @ }", false, true),
    ("1.times { @ }", true, false),
    ("def f = { @ }\n    f()", true, false),
    ("val f = { @ }\n    f()", false, true),
    ("println(1); @", true, true),
    ("api 'org.ex:one:1'; @", true, false),
    ("some.thing {\n        @\n    }", true, true),
    (
        "api(\"org.ex:one:1\")\n    @\n    api(\"org.ex:two:1\")",
        true,
        true,
    ),
];

/// How the block is reached, and what adds a dependency without one.
const BLOCK: &[Form] = &[
    ("dependencies {\n    @\n}", true, true),
    ("dependencies { @ }", true, true),
    ("dependencies() { @ }", true, false),
    ("project.dependencies {\n    @\n}", true, true),
    ("dependencies({ @ })", true, false),
    ("def more = { @ }\ndependencies more", true, false),
    ("def more = { @ }\ndependencies(more)", true, false),
    ("ext.more = {\n    @\n}\ndependencies ext.more", true, false),
    ("dependencies.with {\n    @\n}", true, false),
    ("with(dependencies) {\n    @\n}", false, true),
    ("dependencies.apply { @ }", false, true),
    ("def h = dependencies\nh.with { @ }", true, false),
    ("val h = dependencies\nh.run { @ }", false, true),
    ("project.\"dependencies\" { @ }", true, false),
    (
        "def more(h) {\n    h.with { @ }\n}\nmore(dependencies)",
        true,
        false,
    ),
    (
        "fun DependencyHandler.more() {\n    @\n}\ndependencies { more() }",
        false,
        true,
    ),
    (
        "extensions.getByName('dependencies').with { @ }",
        true,
        false,
    ),
];

/// Statements that need no block.
const PLAIN: &[Form] = &[
    (
        "dependencies.add(\"implementation\", \"org.ex:left:1\")",
        true,
        true,
    ),
    (
        "dependencies.implementation(\"org.ex:left:1\")",
        true,
        false,
    ),
    ("dependencies.implementation 'org.ex:left:1'", true, false),
    (
        "getDependencies().add(\"implementation\", \"org.ex:left:1\")",
        true,
        false,
    ),
    ("configurations.own.dependencies.add(LEFT_DEP)", true, false),
    ("configurations.own.dependencies << LEFT_DEP", true, false),
    (
        "configurations[\"own\"].dependencies.add(LEFT_DEP)",
        true,
        true,
    ),
    (
        "configurations { own { defaultDependencies { add(LEFT_DEP) } } }",
        true,
        false,
    ),
    (
        "configurations.named(\"own\") { withDependencies { add(LEFT_DEP) } }",
        false,
        true,
    ),
    (
        "val c = configurations.detachedConfiguration(LEFT_DEP)",
        false,
        true,
    ),
    (
        "def c = configurations.detachedConfiguration(dependencies.create('org.ex:left:1'))",
        true,
        false,
    ),
    (
        "['org.ex:left:1'].each { d -> dependencies.add('own', d) }",
        true,
        false,
    ),
    (
        "listOf(\"org.ex:left:1\").forEach(dependencies::implementation)",
        false,
        true,
    ),
    (
        "['org.ex:left:1'].each(dependencies.&implementation)",
        true,
        false,
    ),
    (
        "dependencyManagement {\n    imports { mavenBom('org.ex:left:1') }\n}",
        true,
        false,
    ),
    (
        "dependencyManagement.imports { mavenBom 'org.ex:left:1' }",
        true,
        false,
    ),
    ("evaluate(new File('more.gradle'))", true, false),
    ("apply from: 'more.gradle'", true, false),
    ("apply(from = \"more.gradle\")", false, true),
    ("apply plugin: AddsLeft", true, false),
    ("apply<AddsLeft>()", false, true),
    ("pluginManager.apply(\"adds.left\")", true, true),
];

/// What can be around a statement of the script.
const OUTSIDE: &[Form] = &[
    ("@", true, true),
    ("afterEvaluate {\n    @\n}", true, true),
    ("if (x) { @ }", true, true),
    ("def f() {\n    @\n}\nf()", true, false),
    ("fun f() {\n    @\n}\nf()", false, true),
    ("ext.f = {\n    @\n}\next.f()", true, false),
    ("['a'].each { n -> @ }", true, false),
    ("listOf(\"a\").forEach { n ->\n    @\n}", false, true),
    ("plugins.withId(\"java\") { @ }", true, true),
    ("project.with { @ }", true, false),
];

/// The files, with the script for `@`; the first path is Groovy's.
type Place = &'static [(&'static str, &'static str, &'static str)];
const SETTINGS: (&str, &str, &str) = (
    "settings.gradle",
    "settings.gradle.kts",
    "include(\":svc\")\n",
);
const EMPTY: (&str, &str, &str) = ("svc/build.gradle", "svc/build.gradle.kts", "");
const LEFT_CLASS: (&str, &str, &str) = (
    "buildSrc/src/main/kotlin/AddsLeft.kt",
    "buildSrc/src/main/kotlin/AddsLeft.kt",
    "class AddsLeft : Plugin<Project> {\n    override fun apply(p: Project) { p.dependencies.add(\"api\", \"org.ex:left:1\") }\n}\nobject Left { fun add(h: DependencyHandler) { h.add(\"api\", \"org.ex:left:1\") } }\n",
);
const PLACES: &[Place] = &[
    &[
        SETTINGS,
        LEFT_CLASS,
        ("svc/build.gradle", "svc/build.gradle.kts", "@"),
    ],
    &[
        SETTINGS,
        LEFT_CLASS,
        ("build.gradle", "build.gradle.kts", "subprojects {\n@\n}"),
        EMPTY,
    ],
    &[
        SETTINGS,
        LEFT_CLASS,
        ("build.gradle", "build.gradle.kts", "allprojects { @ }"),
        EMPTY,
    ],
    &[
        SETTINGS,
        LEFT_CLASS,
        (
            "build.gradle",
            "build.gradle.kts",
            "project(\":svc\") {\n@\n}",
        ),
        EMPTY,
    ],
    &[
        SETTINGS,
        LEFT_CLASS,
        (
            "build.gradle",
            "build.gradle.kts",
            "configure(subprojects) {\n@\n}",
        ),
        EMPTY,
    ],
    // A plugin that is a script.
    &[
        SETTINGS,
        LEFT_CLASS,
        (
            "buildSrc/src/main/groovy/conv.gradle",
            "buildSrc/src/main/kotlin/conv.gradle.kts",
            "@",
        ),
        (
            "svc/build.gradle",
            "svc/build.gradle.kts",
            "plugins { id(\"conv\") }\n",
        ),
    ],
    // One of an included build with another name than usual.
    &[
        (
            "settings.gradle",
            "settings.gradle.kts",
            "includeBuild(\"tooling\")\ninclude(\":svc\")\n",
        ),
        LEFT_CLASS,
        (
            "tooling/src/main/groovy/conv.gradle",
            "tooling/src/main/kotlin/conv.gradle.kts",
            "@",
        ),
        (
            "svc/build.gradle",
            "svc/build.gradle.kts",
            "plugins { id(\"conv\") }\n",
        ),
    ],
    // A project of an included build.
    &[
        (
            "settings.gradle",
            "settings.gradle.kts",
            "includeBuild(\"svc\")\n",
        ),
        ("svc/settings.gradle", "svc/settings.gradle.kts", ""),
        (
            "svc/buildSrc/src/main/kotlin/AddsLeft.kt",
            "svc/buildSrc/src/main/kotlin/AddsLeft.kt",
            LEFT_CLASS.2,
        ),
        ("svc/build.gradle", "svc/build.gradle.kts", "@"),
    ],
    // A script that is applied.
    &[
        SETTINGS,
        LEFT_CLASS,
        ("svc/more.gradle", "svc/more.gradle.kts", "@"),
        (
            "svc/build.gradle",
            "svc/build.gradle.kts",
            "apply(from = \"more.gradle.kts\")\napply from: 'more.gradle'\n",
        ),
    ],
    // From settings.
    &[
        (
            "settings.gradle",
            "settings.gradle.kts",
            "include(\":svc\")\ngradle.beforeProject {\n@\n}\n",
        ),
        LEFT_CLASS,
        EMPTY,
    ],
];

/// The value of a variable: from the script, a property, or nowhere.
const GIVEN: [(&str, &str); 3] = [
    ("", "LEFT=left\nCONF=own\n"),
    (
        "def LEFT = 'none'\ndef LEFT_DEP = 'org.ex:none:1'\nLEFT = 'left'\n",
        "",
    ),
    ("", "left=none\n"),
];

fn scripts() -> impl Iterator<Item = (Vec<(String, String)>, String)> {
    [false, true].into_iter().flat_map(|kotlin| {
        let on = move |f: &&Form| if kotlin { f.2 } else { f.1 };
        let blocks = DECLARED.iter().filter(on).flat_map(move |d| {
            AROUND.iter().filter(on).flat_map(move |a| {
                let s = a.0.replace('@', d.0);
                BLOCK.iter().filter(on).map(move |b| b.0.replace('@', &s))
            })
        });
        let plain = PLAIN.iter().filter(on).map(|p| p.0.to_string());
        let tops = plain.chain(blocks).enumerate();
        tops.flat_map(move |(k, top)| {
            // Every place, and with them each form around the statement.
            PLACES.iter().enumerate().map(move |(p, place)| {
                let outside: Vec<&Form> = OUTSIDE.iter().filter(on).collect();
                let out = outside[(k + p + k / outside.len()) % outside.len()];
                let (before, props) = GIVEN[(k + p) % GIVEN.len()];
                let before = if kotlin { "" } else { before };
                let script = format!("{before}{}\n", out.0.replace('@', &top));
                let mut files: Vec<(String, String)> = place
                    .iter()
                    .map(|(g, k, t)| {
                        let path = if kotlin { *k } else { *g };
                        (path.to_string(), t.replace('@', &script))
                    })
                    .collect();
                files.push(("gradle.properties".into(), props.into()));
                (files, script)
            })
        })
    })
}

/// Whether the project `svc` has the row, or a file that counts for it says
/// that something is missing.
fn said(files: &[(String, String)]) -> bool {
    let out = parse_all(files, &[]);
    // A row without a usable name says so for its own module.
    let row = out.dependencies.iter().any(|d| {
        let module = out.modules.get(d.module.0 as usize);
        let nameless = matches!(&d.target, Resolution::Unresolved { reason }
            if !reason.contains("matches no project"));
        (nameless || d.coordinate.name == "org.ex:left") && module.is_some_and(|m| m.path == "svc")
    });
    let counts = |path: &str| ["", "svc"].contains(&dirname(path));
    let noted = out
        .diagnostics
        .iter()
        .any(|d| d.message.starts_with(not_in_full::PREFIX) && counts(&d.provenance.path));
    row || noted
}

fn check(every: usize) {
    const THREADS: usize = 4;
    let part = |t: usize| {
        let mine = scripts().step_by(every).skip(t).step_by(THREADS);
        let mut n = 0usize;
        let mut silent = Vec::new();
        for (files, script) in mine {
            n += 1;
            if !said(&files) {
                let paths: Vec<&String> = files.iter().map(|f| &f.0).collect();
                silent.push(format!("{paths:?}\n{script}"));
            }
        }
        (n, silent)
    };
    let mut n = 0usize;
    let mut silent = Vec::new();
    std::thread::scope(|s| {
        let all: Vec<_> = (0..THREADS).map(|t| s.spawn(move || part(t))).collect();
        for h in all {
            let (some, bad) = h.join().unwrap();
            n += some;
            silent.extend(bad);
        }
    });
    assert!(n >= 1000, "{n}");
    println!("{n} scripts, {} silent", silent.len());
    silent.truncate(20);
    assert!(silent.is_empty(), "{}", silent.join("\n---\n"));
}

/// A fixed part of [`every_form_of_a_declaration_is_read_or_noted`].
#[test]
fn a_declaration_is_read_or_noted() {
    check(97);
}

#[test]
#[ignore = "every combination; run it when the rule changes"]
fn every_form_of_a_declaration_is_read_or_noted() {
    check(1);
}
