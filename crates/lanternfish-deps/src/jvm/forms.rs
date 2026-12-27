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
    (
        "pluginManager.apply(\"java\"); plugins.withId(\"java\") { @ }",
        true,
        true,
    ),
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
    // Where the script itself gives `LEFT_DEP`, Gradle has that package.
    let gives = |text: &str| text.contains("LEFT_DEP = 'org.ex:none:1'");
    let uses = |text: &str| text.matches("LEFT_DEP").count() > 1;
    let is_none = files.iter().any(|(_, t)| gives(t) && uses(t));
    let is_left = |name: &str| name == "org.ex:left" || (is_none && name == "org.ex:none");
    // A row without a usable name says so for its own module.
    let row = out.dependencies.iter().any(|d| {
        let module = out.modules.get(d.module.0 as usize);
        let nameless = matches!(&d.target, Resolution::Unresolved { reason }
            if !reason.contains("matches no project"));
        (nameless || is_left(&d.coordinate.name)) && module.is_some_and(|m| m.path == "svc")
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

/// Statements of a build for `svc` that declare `org.ex:left` there, put
/// together by hand from fewer parts than [`scripts`] has and to a greater
/// depth: a declaring call, two things around it, what is around the block,
/// and what is around that.
mod nested {
    use super::{LEFT_CLASS, said};

    /// A declaring call of a `dependencies` block.
    const CALLS: &[&str] = &[
        "implementation 'org.ex:left:1'",
        "implementation(LEFT_DEP)",
        "add('implementation', LEFT_DEP)",
        "own LEFT_DEP",
        "\"$CONF\"(LEFT_DEP)",
        "shade(LEFT_DEP)",
        "helper.shade(LEFT_DEP)",
        "helper.file(LEFT_DEP, delegate)",
        "Left.get(delegate)",
        "ext.shade(LEFT_DEP)",
        "handler << LEFT_DEP",
        "[LEFT_DEP].each(this.&shade)",
        "println(\"${shade(LEFT_DEP)}\")",
        "LEFT_DEP.with { shade(it) }",
    ];

    /// What is around a statement or an expression there.
    const WRAPS: &[&str] = &[
        "@",
        "def d = @",
        "def d = [@]",
        "def d = true ? @ : null",
        "def (d, e) = [@, 1]",
        "ext.d = @",
        "if (@) { }",
        "if (x && @) { println(1) }",
        "if (x) { @ }",
        "if (x) @",
        "if (x) { } else @",
        "while (@) { }",
        "switch (@) { case 1: break }",
        "for (d in [@]) { }",
        "for (d in [1]) { @ }",
        "[1].each { @ }",
        "[1].collect { d -> @ }",
        "println(1); @",
        "api('org.ex:one:1') { @ }",
        "try { @ } finally { }",
        "def c = { @ }; c()",
        "with { @ }",
        "println(@)",
        "logger.info(\"x\", @)",
    ];

    /// The block.
    const BLOCKS: &[&str] = &[
        "dependencies { @ }",
        "dependencies {\n    @\n}",
        "project.dependencies { @ }",
        "import a.B; dependencies { @ }",
        "testing { suites { test { dependencies { @ } } } }",
        "testing.suites.named('test') { dependencies { @ } }",
        "configurations { own { dependencies { @ } } }",
    ];

    /// Statements that are no expression, or are one that only reads when
    /// they stand for a value.
    const STATEMENTS: &[&str] = &["addsLeft", "helper.addsLeft", "helper.left = LEFT_DEP"];

    /// What is around one of those.
    const AROUND: &[&str] = &[
        "@",
        "if (x) { @ }",
        "if (x) { } else @",
        "for (d in [1]) { @ }",
        "[1].each { @ }",
        "println(1); @",
        "api('org.ex:one:1') { @ }",
        "try { @ } finally { }",
        "def c = { @ }; c()",
        "with { @ }",
    ];

    /// What is around the block, or around a statement without one.
    const OUTER: &[&str] = &[
        "@",
        "if (x) { @ }",
        "afterEvaluate { @ }",
        "def f() { @ }\nf()",
        "void f() { @ }\nf()",
        "def f = { @ }\nf()",
        "ext.f = { @ }\next.f()",
        "[1].each { @ }",
        "apply plugin: 'java'; plugins.withId('java') { @ }",
        "project.with { @ }",
        "some { thing { @ } }",
    ];

    /// Statements that need no block.
    const ALONE: &[&str] = &[
        "import a.B; dependencies.add('api', LEFT_DEP)",
        "import a.B\ndependencies.add('api', LEFT_DEP)",
        "configurations.own.fromDependencyCollector(left)",
        "configurations { own { fromDependencyCollector(left) } }",
        "configurations.own.shade(LEFT_DEP)",
        "configurations.own.shade LEFT_DEP",
        "configurations['own'].shade(LEFT_DEP)",
        "configurations.getByName('own').shade(LEFT_DEP)",
        "configurations.named('own') { shade(LEFT_DEP) }",
        "configurations.own { shade LEFT_DEP }",
        "configurations { shade(LEFT_DEP) }",
        "configurations { own { shade(LEFT_DEP) } }",
        "configurations { own.shade(LEFT_DEP) }",
        "configurations.all { c -> c.shade(LEFT_DEP) }",
        "testing { suites { test { useLeft('1') } } }",
        "testing { suites { test { useJUnit('1') } } }",
        "testing { suites { test { useTestNG() } } }",
        "testing { suites { test { shade(LEFT_DEP) } } }",
        "testing { suites { more(JvmTestSuite) { } } }",
        "testing { suites { register('more', JvmTestSuite) } }",
        "testing { suites.create('more', JvmTestSuite) }",
        "testing { shade(LEFT_DEP) }",
        "testing.suites { test { useSpock('1') } }",
        "testing.suites.test { useKotlinTest('1') }",
        "testing.suites.test.useJUnit('1')",
        "testing.suites.test.useJUnitJupiter()",
        "testing.suites.register('more', JvmTestSuite) { }",
        "testing.suites.configureEach { useTestNG('1') }",
        "testing.suites.named('test') { useJUnit() }",
        "def s = testing.suites\ns.shade(LEFT_DEP)",
        "def t = testing\nt.shade(LEFT_DEP)",
        "def t = extensions.getByType(TestingExtension)",
    ];

    /// Code of the root script, or of a script beside `svc`, that declares
    /// for `svc`.
    const FOR_OTHERS: &[&str] = &[
        "def f(p) { p.dependencies { @ } }\nf(project(':svc'))",
        "def f(p) { p.dependencies { @ } }; f(project(':svc'))",
        "void f(Project p) {\n    p.dependencies {\n        @\n    }\n}\nf(project(':svc'))",
        "def f = { p -> p.dependencies { @ } }\nf(project(':svc'))",
        "ext.f = { Project p -> p.dependencies { @ } }\next.f(project(':svc'))",
        "project(':svc').with { dependencies { @ } }",
        "project(':svc').with { p -> p.dependencies { @ } }",
        "[project(':svc')].each { p -> p.dependencies { @ } }",
        "[project(':svc')].each { it.dependencies { @ } }",
        "[project(':svc')].each { p -> p.with { dependencies { @ } } }",
        "def p = project(':svc')\np.dependencies { @ }",
        "project(':svc').dependencies { @ }",
        "project(':svc') { dependencies { @ } }",
        "project(':svc') { p -> p.dependencies { @ } }",
        "configure(project(':svc')) { dependencies { @ } }",
        "configure([project(':svc')]) { dependencies { @ } }",
        "project(':svc').afterEvaluate { dependencies { @ } }",
        "project(':svc').dependencies.add('api', LEFT_DEP)",
        "def f(p) { p.dependencies.add('api', LEFT_DEP) }\nf(project(':svc'))",
        "rootProject.subprojects { dependencies { @ } }",
        "rootProject.subprojects.each { p -> p.dependencies { @ } }",
        "rootProject.allprojects { p -> p.dependencies.add('api', LEFT_DEP) }",
        "findProject(':svc').dependencies { @ }",
        "x.doFirst(project(':svc')) { dependencies { @ } }",
        "evaluationDependsOn(':svc').dependencies { @ }",
        "evaluationDependsOn(':svc').dependencies.add('api', LEFT_DEP)",
        "def p = evaluationDependsOn(':svc')\np.dependencies { @ }",
        "project(':svc').configurations.api.dependencies.add(LEFT_DEP)",
        "project(':svc').configurations['api'].dependencies << LEFT_DEP",
        "project(':svc').configurations.api.fromDependencyCollector(left)",
        "project(':svc').configurations { api { shade(LEFT_DEP) } }",
        "project(':svc').configurations.api.shade LEFT_DEP",
        "project(':svc').extensions.getByName('dependencies').add('api', LEFT_DEP)",
        "project(':svc', { dependencies.add('api', LEFT_DEP) })",
        "rootProject.childProjects['svc'].dependencies { @ }",
        "rootProject.subprojects.each { it.configurations.api.dependencies.add(LEFT_DEP) }",
        "rootProject.subprojects.each { it.with { dependencies.add('api', LEFT_DEP) } }",
        "rootProject.subprojects.each { it.plugins.withId('java') { p -> it.dependencies { @ } } }",
    ];

    // The same for Kotlin.
    const K_CALLS: &[&str] = &[
        "implementation(\"org.ex:left:1\")",
        "add(\"implementation\", LEFT_DEP)",
        "\"own\"(LEFT_DEP)",
        "shade(LEFT_DEP)",
        "helper.shade(LEFT_DEP)",
        "Left.get(this)",
        "implementation.bundle(LEFT_DEP)",
        "listOf(LEFT_DEP).forEach(::shade)",
        "println(\"${shade(LEFT_DEP)}\")",
        "LEFT_DEP.let { shade(it) }",
        "this shade LEFT_DEP",
        "LEFT_DEP shade \"api\"",
    ];

    /// Statements with a sign that runs code: no value is wanted.
    const K_SIGNS: &[&str] = &["+LEFT_DEP", "-LEFT_DEP", "!LEFT_DEP", "+\"org.ex:left:1\""];

    /// What is around one of those.
    const K_AROUND: &[&str] = &[
        "@",
        "if (x) { @ }",
        "if (x) @",
        "if (x) { } else @",
        "for (d in listOf(1)) @",
        "listOf(1).forEach { d -> @ }",
        "println(1); @",
        "run { @ }",
    ];

    /// What the build defines for its scripts, and how one of these uses it
    /// without a name that is called.
    const K_DEFINED: &[(&str, &str)] = &[
        ("operator fun Project.unaryPlus()", "+project"),
        ("operator fun Project.not()", "!project"),
        ("operator fun Project.plus(x: Any)", "project + LEFT_DEP"),
        (
            "operator fun Project.plusAssign(x: Any)",
            "project += LEFT_DEP",
        ),
        (
            "operator fun Project.minusAssign(x: Any)",
            "project -= LEFT_DEP",
        ),
        ("operator fun Project.get(x: Any)", "project[LEFT_DEP]"),
        (
            "operator fun Project.set(x: Any, y: Any)",
            "project[LEFT_DEP] = 1",
        ),
        ("operator fun Project.invoke(x: Any)", "project(LEFT_DEP)"),
        (
            "operator fun Project.contains(x: Any)",
            "LEFT_DEP in project",
        ),
        ("operator fun Project.rangeTo(x: Any)", "project..LEFT_DEP"),
        ("operator fun Project.component1()", "val (d) = project"),
        (
            "operator fun Project.getValue(x: Any, y: Any)",
            "val d by project",
        ),
        ("infix fun Project.shade(x: Any)", "project shade LEFT_DEP"),
        ("val Project.addsLeft: Unit get()", "addsLeft"),
        ("val Project.addsLeft get()", "val d = project.addsLeft"),
        (
            "var Project.left: String\n    get() = \"\"\n    set(x)",
            "left = \"1\"",
        ),
        (
            "val addsLeft: Project.() -> Unit =",
            "project.run(addsLeft)",
        ),
    ];
    const K_WRAPS: &[&str] = &[
        "@",
        "val d = @",
        "val d: Any = @",
        "val d by lazy { @ }",
        "val d = listOf(@)",
        "if (@) { }",
        "if (x) @ else println(1)",
        "val d = if (x) @ else null",
        "when (@) { else -> println(1) }",
        "when (x) { 1 -> @ }",
        "for (d in listOf(@)) { }",
        "listOf(1).forEach { d -> @ }",
        "println(1); @",
        "api(\"org.ex:one:1\") { @ }",
        "val c = { @ }; c()",
        "run { @ }",
        "x?.let { @ }",
    ];
    const K_BLOCKS: &[&str] = &[
        "dependencies { @ }",
        "dependencies {\n    @\n}",
        "project.dependencies { @ }",
        "import a.B; dependencies { @ }",
        "testing { suites { val test by getting(JvmTestSuite::class) { dependencies { @ } } } }",
        "testing.suites.named<JvmTestSuite>(\"test\") { dependencies { @ } }",
        "kotlin { sourceSets { commonMain { dependencies { @ } } } }",
        "kotlin { sourceSets { commonMain.dependencies { @ } } }",
    ];
    const K_OUTER: &[&str] = &[
        "@",
        "if (x) { @ }",
        "afterEvaluate { @ }",
        "fun f() { @ }\nf()",
        "fun Project.f() { @ }\nf()",
        "fun Project.f() = @\nf()",
        "val f = { @ }\nf()",
        "listOf(1).forEach { @ }",
        "project.run { @ }",
        "some { @ }",
    ];
    const K_ALONE: &[&str] = &[
        "configurations.named(\"own\") { fromDependencyCollector(left) }",
        "configurations[\"own\"].shade(LEFT_DEP)",
        "configurations { \"own\" { shade(LEFT_DEP) } }",
        "configurations { create(\"own\") { shade(LEFT_DEP) } }",
        "val own by configurations.creating { shade(LEFT_DEP) }",
        "testing { suites { val test by getting(JvmTestSuite::class) { useJUnitJupiter() } } }",
        "testing { suites { val more by registering(JvmTestSuite::class) } }",
        "testing { suites { withType<JvmTestSuite> { useJUnit(\"1\") } } }",
        "testing { suites { register<JvmTestSuite>(\"more\") } }",
        "testing.suites.register<JvmTestSuite>(\"more\") { }",
        "testing.suites.named<JvmTestSuite>(\"test\") { useTestNG() }",
        "val more by testing.suites.registering(JvmTestSuite::class) { }",
        "val s = the<TestingExtension>()",
    ];
    const K_FOR_OTHERS: &[&str] = &[
        "fun f(p: Project) { p.dependencies { @ } }\nf(project(\":svc\"))",
        "fun f(p: Project) = p.dependencies { @ }\nf(project(\":svc\"))",
        "fun Project.f() { dependencies { @ } }\nproject(\":svc\").f()",
        "fun Project.f() = dependencies { @ }\nproject(\":svc\").f()",
        "val f = { p: Project -> p.dependencies { @ } }\nf(project(\":svc\"))",
        "project(\":svc\").run { dependencies { @ } }",
        "with(project(\":svc\")) { dependencies { @ } }",
        "listOf(project(\":svc\")).forEach { p -> p.dependencies { @ } }",
        "listOf(project(\":svc\")).forEach { it.dependencies { @ } }",
        "listOf(project(\":svc\")).forEach { it.run { dependencies { @ } } }",
        "project(\":svc\").afterEvaluate { dependencies { @ } }",
        "project(\":svc\").plugins.withId(\"java\") { dependencies { @ } }",
        "project(\":svc\").pluginManager.withPlugin(\"java\") { dependencies { @ } }",
        "configure(listOf(project(\":svc\"))) { dependencies { @ } }",
        "rootProject.subprojects { dependencies { @ } }",
    ];

    type Build = Vec<(String, String)>;

    fn build(at: &str, script: &str, kotlin: bool) -> Build {
        let end = if kotlin { ".kts" } else { "" };
        [
            ("settings.gradle", "include(':svc', ':other')\n"),
            (LEFT_CLASS.0, LEFT_CLASS.2),
            ("build.gradle", ""),
            ("svc/build.gradle", ""),
            ("other/build.gradle", ""),
        ]
        .iter()
        .map(|(p, t)| {
            let own = if *p == at { script } else { t };
            let end = if p.ends_with(".gradle") { end } else { "" };
            (format!("{p}{end}"), own.to_string())
        })
        .collect()
    }

    /// Each build once, always in the same order.
    fn all() -> impl Iterator<Item = Build> {
        let inner = CALLS.iter().flat_map(|c| {
            WRAPS.iter().flat_map(move |a| {
                let one = a.replace('@', c);
                WRAPS.iter().map(move |b| b.replace('@', &one))
            })
        });
        // Every two wraps of every call, each in the next block.
        let deep = inner.enumerate().map(|(k, s)| {
            let block = BLOCKS[k % BLOCKS.len()].replace('@', &s);
            let k = k / BLOCKS.len();
            OUTER[k % OUTER.len()].replace('@', &block)
        });
        // Every block and what is around it, with every call.
        let wide = CALLS.iter().flat_map(|c| {
            BLOCKS.iter().flat_map(move |b| {
                let b = b.replace('@', c);
                OUTER.iter().map(move |o| o.replace('@', &b))
            })
        });
        let alone = ALONE
            .iter()
            .flat_map(|s| OUTER.iter().map(move |o| o.replace('@', s)));
        let statements = STATEMENTS.iter().flat_map(|c| {
            AROUND.iter().flat_map(move |a| {
                let s = a.replace('@', c);
                BLOCKS.iter().map(move |b| b.replace('@', &s))
            })
        });
        let own = deep.chain(statements).chain(wide).chain(alone);
        let own = own.map(|s| build("svc/build.gradle", &s, false));
        let others = FOR_OTHERS.iter().flat_map(|f| {
            ["api 'org.ex:left:1'", "shade(LEFT_DEP)"]
                .into_iter()
                .flat_map(move |c| {
                    let s = f.replace('@', c);
                    ["build.gradle", "other/build.gradle"].map(|at| build(at, &s, false))
                })
        });
        // The same by a script that `other` applies, and by a plugin.
        let through = FOR_OTHERS.iter().flat_map(|f| {
            let s = f.replace('@', "api 'org.ex:left:1'");
            [
                ("other/more.gradle", "apply from: 'more.gradle'\n"),
                (
                    "buildSrc/src/main/groovy/more.gradle",
                    "plugins { id 'more' }\n",
                ),
            ]
            .map(|(path, user)| {
                let mut files = build("other/build.gradle", user, false);
                files.push((path.to_string(), s.clone()));
                files
            })
        });
        own.chain(others).chain(through).chain(kotlin())
    }

    fn kotlin() -> impl Iterator<Item = Build> {
        let inner = K_CALLS
            .iter()
            .flat_map(|c| K_WRAPS.iter().map(move |a| a.replace('@', c)));
        let deep = inner.flat_map(|s| {
            K_BLOCKS.iter().enumerate().map(move |(k, b)| {
                let k = (k + s.len()) % K_OUTER.len();
                K_OUTER[k].replace('@', &b.replace('@', &s))
            })
        });
        let alone = K_ALONE
            .iter()
            .flat_map(|s| K_OUTER.iter().map(move |o| o.replace('@', s)));
        let own = deep.chain(alone);
        let own = own.map(|s| build("svc/build.gradle", &s, true));
        let others = K_FOR_OTHERS.iter().flat_map(|f| {
            ["api(\"org.ex:left:1\")", "shade(LEFT_DEP)"]
                .into_iter()
                .flat_map(move |c| {
                    let s = f.replace('@', c);
                    ["build.gradle", "other/build.gradle"].map(|at| build(at, &s, true))
                })
        });
        let signs = K_SIGNS.iter().flat_map(|c| {
            K_AROUND.iter().flat_map(move |a| {
                let s = a.replace('@', c);
                K_BLOCKS.iter().map(move |b| b.replace('@', &s))
            })
        });
        let signs = signs.map(|s| build("svc/build.gradle", &s, true));
        let defined = K_DEFINED.iter().flat_map(|(source, script)| {
            // In a file without a class.
            let code = format!("{source} {{ project.dependencies.add(\"api\", LEFT_DEP) }}\n");
            K_OUTER.iter().map(move |o| {
                let mut files = build("svc/build.gradle", &o.replace('@', script), true);
                files.push(("buildSrc/src/main/kotlin/more.kt".into(), code.clone()));
                files
            })
        });
        own.chain(others).chain(signs).chain(defined)
    }

    /// How a variable `V` gets the value `@`, in the script that uses it.
    const SETS: &[&str] = &[
        "ext.V = '@'",
        "ext { V = '@' }",
        "ext['V'] = '@'",
        "ext.set('V', '@')",
        "ext { set('V', '@') }",
        "project.ext.V = '@'",
        "if (x) { ext.V = '@' }",
        "if (x) ext.V = '@'",
        "if (x) { } else { ext.V = '@' }",
        "xs.each { ext.V = '@' }",
        "afterEvaluate { ext.V = '@' }",
        "def b = '@'\next.V = b",
        "ext.b = '@'\next.V = \"$b\"",
    ];

    /// The same from the script of another project.
    const SETS_AWAY: &[&str] = &[
        "rootProject.ext.V = '@'",
        "rootProject.ext.set('V', '@')",
        "rootProject.ext['V'] = '@'",
        "rootProject.allprojects { ext.V = '@' }",
        "project(':svc').ext.V = '@'",
        "project(':svc') { ext.V = '@' }",
        "evaluationDependsOn(':svc').ext.V = '@'",
    ];

    /// How the name of the package is made with it.
    const USES: &[&str] = &[
        "api \"org.ex:$V:1\"",
        "api \"org.ex:${V}:1\"",
        "api group: 'org.ex', name: V",
        "api(platform(\"org.ex:$V:1\"))",
        "api \"org.ex:${project.V}:1\"",
        "api \"org.ex:${rootProject.ext.V}:1\"",
        "add('api', \"org.ex:$V:1\")",
    ];

    /// Builds in which the variable has the value `left` after another one,
    /// from the same script, another or a property: which of them it has
    /// where it is used is not said by the texts.
    fn values() -> impl Iterator<Item = Build> {
        let uses = |k: usize| format!("dependencies {{ {} }}\n", USES[k % USES.len()]);
        let pairs = SETS.iter().flat_map(|a| SETS.iter().map(move |b| (a, b)));
        let own = pairs.enumerate().flat_map(move |(k, (a, b))| {
            let (a, b) = (a.replace('@', "none"), b.replace('@', "left"));
            let maybe = b.contains("x)") || b.contains("{ ext.V");
            // Both in one script, that of the root or its own.
            let both = format!("{a}\n{b}\n");
            let root = [
                ("build.gradle", both.clone()),
                ("svc/build.gradle", uses(k)),
            ];
            let svc = [("svc/build.gradle", format!("{both}{}", uses(k)))];
            // The one that need not run in its own, and the other in the root.
            // (`rootProject.ext.V` is only what the root has.)
            let own = USES.len() - 2;
            let b = format!("{b}\n{}", uses(k + usize::from(k % USES.len() == own)));
            let split = maybe.then(|| vec![("build.gradle", a), ("svc/build.gradle", b)]);
            [Some(root.to_vec()), Some(svc.to_vec()), split]
                .into_iter()
                .flatten()
        });
        let away = SETS_AWAY.iter().enumerate().flat_map(move |(k, b)| {
            ["ext.V = 'none'", "ext { V = 'none' }"].map(|a| {
                vec![
                    ("build.gradle", format!("{a}\n")),
                    ("other/build.gradle", b.replace('@', "left")),
                    ("svc/build.gradle", uses(k)),
                ]
            })
        });
        own.chain(away).map(|given| {
            let mut files = build("", "", false);
            for (path, text) in given {
                files.retain(|f| f.0 != path);
                files.push((path.to_string(), text));
            }
            files
        })
    }

    /// Whatever is around a call that declares, the project has the row or a
    /// file that counts for it is noted.
    #[test]
    fn a_call_that_declares_is_read_or_noted_wherever_it_stands() {
        const THREADS: usize = 4;
        let part = |t: usize| {
            let mine = all().chain(values()).skip(t).step_by(THREADS);
            let bad = |f: &Build| !said(f);
            let one = |f: Build| {
                let texts = f.into_iter().filter(|(p, t)| {
                    (p.contains("build.gradle") || p.contains("more.")) && !t.is_empty()
                });
                texts
                    .map(|(p, t)| {
                        format!(
                            "{p}
{t}
"
                        )
                    })
                    .collect::<String>()
            };
            mine.filter(bad).map(one).collect::<Vec<_>>()
        };
        let mut silent = Vec::new();
        std::thread::scope(|s| {
            let part = &part;
            let all: Vec<_> = (0..THREADS).map(|t| s.spawn(move || part(t))).collect();
            for h in all {
                silent.extend(h.join().unwrap());
            }
        });
        silent.sort();
        let n = silent.len();
        silent.truncate(40);
        assert!(silent.is_empty(), "{n} silent\n{}", silent.join("---\n"));
    }
}
