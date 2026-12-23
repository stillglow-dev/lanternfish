//! Tables over what [`super::gradle`] notes: the value of a variable, the
//! other projects that a script reaches, and each thing that the rule and
//! the places name.

use super::tests::{notes_of, parse_all};
use crate::model::DiagCode;

/// `(project, name, version, whether the version is certain)` of each row
/// of `svc`, and the folders of the scripts that are noted.
type Told = (Vec<(String, Option<String>, bool)>, Vec<String>);

/// A build with the script `root` at its root, `svc` and `other` below, and
/// `more` files.
fn told(root: &str, svc: &str, more: &[(&str, &str)]) -> Told {
    let mut files = vec![
        ("settings.gradle", "include 'svc', 'other'\n"),
        ("build.gradle", root),
        ("svc/build.gradle", svc),
        ("other/build.gradle", ""),
    ];
    for m in more {
        files.retain(|f| f.0 != m.0);
        files.push(*m);
    }
    let owned: Vec<(String, String)> = files
        .iter()
        .map(|(p, t)| ((*p).to_string(), (*t).to_string()))
        .collect();
    let out = parse_all(&owned, &[]);
    let rows = out.dependencies.iter().filter(|d| {
        let m = out.modules.get(d.module.0 as usize);
        m.is_some_and(|m| m.path == "svc")
    });
    let rows = rows.map(|d| {
        let c = d.constraint.as_ref();
        (
            d.coordinate.name.clone(),
            c.map(|c| c.raw.clone()),
            c.is_none_or(|c| c.parsed),
        )
    });
    let mut at: Vec<String> = notes_of(&owned)
        .iter()
        .map(|n| crate::parser::dirname(n).to_string())
        .collect();
    at.sort();
    at.dedup();
    (rows.collect(), at)
}

/// Whether the module `svc` is noted.
fn svc_noted(root: &str, svc: &str, more: &[(&str, &str)]) -> bool {
    told(root, svc, more).1.iter().any(|d| d == "svc")
}

const NAME: &str = "dependencies { api \"org.ex:left_$sv:1\" }\n";
const VERSION: &str = "dependencies { api \"org.ex:left:$sv\" }\n";

/// `(root script, svc script, more files)` in which `sv` can have more than
/// one value where `svc` uses it.
const UNCERTAIN: &[(&str, &str, &[(&str, &str)])] = &[
    ("if (x) { ext.sv='2.12' } else { ext.sv='2.13' }\n", "", &[]),
    ("ext.sv = f()\next.sv = '2.12'\n", "", &[]),
    ("ext.sv = '2.12'\next.set('sv', '2.13')\n", "", &[]),
    ("ext { set('sv', '2.12') }\next['sv'] = '2.13'\n", "", &[]),
    ("ext.sv = '2.12'\nsetProperty('sv', '2.13')\n", "", &[]),
    ("ext.base = '2.12'\next.sv = base\nbase = '2.13'\n", "", &[]),
    ("", "def base = '2.12'\ndef sv = base\nbase = '2.13'\n", &[]),
    (
        "",
        "def base = '2.12'\ndef sv = \"$base\"\nif (x) { base = '2.13' }\n",
        &[],
    ),
    ("", "def sv = '2.12'\nif (x) sv = '2.13'\n", &[]),
    ("", "def sv = '2.12'\nif (x) { sv = '2.13' }\n", &[]),
    // One path here, and what the other path leaves.
    (
        "",
        "if (x) { ext.sv = '2.12' }\n",
        &[("gradle.properties", "sv=2.13\n")],
    ),
    ("ext.sv = '2.12'\n", "if (x) { ext.sv = '2.13' }\n", &[]),
    ("ext.sv = '2.12'\n", "if (x) ext.sv = '2.13'\n", &[]),
    // A script that is applied, a convention script, and another project.
    (
        "",
        "ext.sv = '2.12'\napply from: 'v.gradle'\n",
        &[("svc/v.gradle", "ext.sv = '2.13'\n")],
    ),
    (
        "ext.sv = '2.12'\n",
        "plugins { id 'conv' }\n",
        &[("buildSrc/src/main/groovy/conv.gradle", "ext.sv = '2.13'\n")],
    ),
    (
        "ext.sv = '2.12'\n",
        "",
        &[("other/build.gradle", "rootProject.ext.sv = '2.13'\n")],
    ),
    (
        "ext.sv = '2.12'\n",
        "",
        &[(
            "other/build.gradle",
            "project(':svc') { ext.sv = '2.13' }\n",
        )],
    ),
    (
        "ext.sv = '2.12'\n",
        "",
        &[("other/build.gradle", "rootProject.ext.set('sv', '2.13')\n")],
    ),
];

/// The same for one value.
const CERTAIN: &[(&str, &str, &[(&str, &str)])] = &[
    ("ext.sv='2.13'\n", "", &[]),
    ("ext { sv = '2.13' }\n", "", &[]),
    ("if (x) { ext.sv='2.13' } else { ext.sv='2.13' }\n", "", &[]),
    ("if (x) { ext.sv='2.13' }\n", "", &[]),
    ("", "def base = '2.13'\ndef sv = base\n", &[]),
    ("ext.sv='2.12'\n", "ext.sv='2.13'\n", &[]),
    ("", "ext.sv='2.13'\n", &[("gradle.properties", "sv=2.12\n")]),
    ("", "", &[("gradle.properties", "sv=2.13\n")]),
    (
        "ext.sv='2.13'\n",
        "",
        &[("other/build.gradle", "ext.sv = '2.12'\n")],
    ),
    ("ext.sv='2.13'\nxs.each { sv -> y }\n", "", &[]),
    (
        "ext.sv='2.13'\n",
        "",
        &[("other/build.gradle", "ext.sv = rootProject.sv\n")],
    ),
];

/// A value that can be another has its row, and the module says so: a name
/// as a module that is not read in full, a version at the row.
#[test]
fn a_value_that_is_not_certain_is_said_to_be_so() {
    for (root, svc, more) in UNCERTAIN {
        let of = format!("{root}---\n{svc}--- {more:?}");
        assert!(svc_noted(root, &format!("{svc}{NAME}"), more), "{of}");
        let (rows, _) = told(root, &format!("{svc}{VERSION}"), more);
        let rows: Vec<_> = rows.iter().filter(|r| r.0 == "org.ex:left").collect();
        let [(_, _, false)] = rows.as_slice() else {
            panic!("{of}: {rows:?}");
        };
    }
    for (root, svc, more) in CERTAIN {
        let of = format!("{root}---\n{svc}--- {more:?}");
        let (rows, notes) = told(root, &format!("{svc}{NAME}"), more);
        assert_eq!(rows[0].0, "org.ex:left_2.13", "{of}");
        assert!(!notes.iter().any(|d| d == "svc"), "{of}");
        let (rows, _) = told(root, &format!("{svc}{VERSION}"), more);
        let want = ("org.ex:left".to_string(), Some("2.13".to_string()), true);
        assert_eq!(rows, [want], "{of}");
    }
}

/// Wherever a value is used, not only in `"g:a:v"`.
#[test]
fn every_use_of_a_value_says_so() {
    let two = "if (x) { ext.sv = '2.12' } else { ext.sv = '2.13' }\n";
    for s in [
        "dependencies { api \"$sv:left:1\" }\n",
        "dependencies { api group: 'org.ex', name: sv }\n",
        "dependencies { api group: sv, name: 'left' }\n",
        "dependencies { api group: 'org.ex', name: \"left_$sv\" }\n",
        "dependencies { api project(\":$sv\") }\n",
        "dependencies { api platform(\"org.ex:left_$sv:1\") }\n",
        "dependencies { api \"org.ex:left_${project.property('sv')}:1\" }\n",
        "dependencies { api \"org.ex:left_${rootProject.ext.sv}:1\" }\n",
    ] {
        assert!(svc_noted(two, s, &[]), "{s}");
        assert!(!svc_noted("ext.sv = '2.13'\n", s, &[]), "{s}");
    }
    // A version, also that of a plugin, and one behind another variable.
    for s in [
        "dependencies { api group: 'org.ex', name: 'left', version: sv }\n",
        "dependencies { api kotlin('stdlib', \"$sv\") }\n",
        "plugins { id 'org.ex.left' version \"$sv\" }\n",
        "def mine = sv\ndependencies { api \"org.ex:left:$mine\" }\n",
    ] {
        let certain = |root: &str| told(root, s, &[]).0.iter().all(|r| r.2);
        assert!(!certain(two), "{s}");
        assert!(certain("ext.sv = '2.13'\n"), "{s}");
    }
    // The block of the root script for its projects, and a parameter.
    let given = "ext.sv = '2.12'\nsubprojects { dependencies { api \"org.ex:left:$sv\" } }\n";
    assert!(!told(given, "ext.sv = '2.13'\n", &[]).0[0].2);
    assert!(told(given, "", &[]).0[0].2);
    let bound = |s: &str| told("ext.sv = '2.12'\n", s, &[]).0[0].2;
    for s in [
        "dependencies { ['1'].each { sv ->\n    api \"org.ex:left:$sv\" } }\n",
        "dependencies { for (sv in ['1']) { api \"org.ex:left:$sv\" } }\n",
        "dependencies { for (sv in ['1'])\n    api \"org.ex:left:$sv\" }\n",
        "def f(sv) {\n    y\n}\ndependencies { if (x) { [1].each { sv ->\n api \"org.ex:left:$sv\" } } }\n",
    ] {
        assert!(!bound(s), "{s}");
    }
    for s in [
        "xs.each { sv -> y }\ndependencies { api \"org.ex:left:$sv\" }\n",
        "dependencies { ['1'].each { sw ->\n    api \"org.ex:left:$sv\" } }\n",
        "def f(sv) { y }\ndependencies { api \"org.ex:left:$sv\" }\n",
    ] {
        assert!(bound(s), "{s}");
    }
    // The map of versions that many builds have.
    let map = "ext.v = [left: '1', right: '2']\n";
    let of = |root: &str| {
        told(
            root,
            "dependencies { api \"org.ex:left:${v.left}\" }\n",
            &[],
        )
        .0
    };
    assert_eq!(of(map)[0].1.as_deref(), Some("1"));
    assert!(of(map)[0].2);
    let copy = "subprojects { ext.v = rootProject.v }\n";
    assert!(of(&format!("{map}{copy}"))[0].2);
    for more in [
        "v.left = '3'\n",
        "v['left'] = '3'\n",
        "v.put('left', '3')\n",
        "v += [left: '3']\n",
    ] {
        assert!(!of(&format!("{map}{more}"))[0].2, "{more}");
    }
}

/// A project that publishes under a value that can be another says so.
#[test]
fn a_published_name_with_such_a_value_is_noted() {
    let run = |root: &str, svc: &str| {
        let files = [
            ("settings.gradle", "include 'svc'\n"),
            ("build.gradle", root),
            ("svc/build.gradle", svc),
        ]
        .map(|(p, t)| (p.to_string(), t.to_string()));
        let out = parse_all(&files, &[]);
        let of = |d: &&crate::model::Diagnostic| {
            d.code == DiagCode::UnevaluatedExpression
                && d.message.starts_with(crate::model::computed_name::PREFIX)
        };
        out.diagnostics
            .iter()
            .find(of)
            .map(|d| d.message.rsplit(' ').next().unwrap_or("").to_string())
    };
    let two = "if (x) { ext.sv = '2.12' } else { ext.sv = '2.13' }\n";
    let group = "plugins { id 'maven-publish' }\ngroup = \"org.ex$sv\"\n";
    let name =
        "plugins { id 'maven-publish' }\ngroup = 'org.ex'\narchivesBaseName = \"left_$sv\"\n";
    assert_eq!(run(two, group).as_deref(), Some("*:svc"));
    assert_eq!(run(two, name).as_deref(), Some("org.ex:*"));
    assert_eq!(run("ext.sv = '1'\n", group), None);
    assert_eq!(run("ext.sv = '1'\n", name), None);
}

/// The script of `other` reaches `svc`, or any project.
#[test]
fn a_project_that_another_script_reaches_is_noted() {
    for s in [
        "project(':svc').configurations.api.dependencies.add(d)\n",
        "project(':svc').configurations.api.fromDependencyCollector(d)\n",
        "project(':svc').configurations.api.more(d)\n",
        "project(':svc').configurations['api'].dependencies.add(d)\n",
        "project(':svc').configurations { api { more(d) } }\n",
        "project(':svc').configurations.named('api') { more(d) }\n",
        "project(':svc').extensions.getByName('dependencies').add('api', d)\n",
        "project(':svc').extensions.getByType(TestingExtension).suites.more(d)\n",
        "project(':svc', { dependencies.add('api', d) })\n",
        "evaluationDependsOn(':svc').dependencies { api 'org.ex:left:1' }\n",
        "evaluationDependsOn(':svc').dependencies.add('api', d)\n",
        "evaluationDependsOn(':svc').configurations.api.dependencies.add(d)\n",
        "def p = evaluationDependsOn(':svc')\np.dependencies.add('api', d)\n",
        "rootProject.childProjects['svc'].dependencies.add('api', d)\n",
        "rootProject.childProjects.svc.dependencies.add('api', d)\n",
        "evaluationDependsOn(path).dependencies.add('api', d)\n",
        "rootProject.project(':svc').dependencies.add('api', d)\n",
    ] {
        let more = [("other/build.gradle", s)];
        assert!(svc_noted("", "", &more), "{s}");
        // The same from a script that `other` applies, and from a plugin.
        let more = [
            ("other/build.gradle", "apply from: 'more.gradle'\n"),
            ("other/more.gradle", s),
        ];
        assert!(svc_noted("", "", &more), "applied: {s}");
        let more = [
            ("other/build.gradle", "plugins { id 'conv' }\n"),
            ("buildSrc/src/main/groovy/conv.gradle", s),
        ];
        assert!(svc_noted("", "", &more), "plugin: {s}");
        // One that nothing applies does nothing.
        let more = [("other/more.gradle", s)];
        assert!(!svc_noted("", "", &more), "not applied: {s}");
    }
    // The script itself adds, and only reads what another project has.
    for s in [
        "rootProject.subprojects.each { dependencies.add('api', project(it.path)) }\n",
        "rootProject.subprojects.each { it.plugins.withId('x') { dependencies.add('api', d) } }\n",
        "rootProject.subprojects.each { if (x) { project.dependencies.add('api', it) } }\n",
        "evaluationDependsOn(':svc')\n",
        "x(project(':svc').configurations.api.files)\n",
        "x(project(':svc').configurations.api)\n",
        "def v = project(':svc').version\n",
        "dependencies { def d = api project(':svc') }\n",
        "x(project(':svc').extensions.getByType(JavaPluginExtension).sourceSets)\n",
    ] {
        let s = format!("dependencies.add('api', d)\n{s}");
        let more = [("other/build.gradle", s.as_str())];
        let (_, notes) = told("", "", &more);
        assert_eq!(notes, ["other"], "{s}");
    }
    // `subprojects` is what is below the project that has the script.
    let conv = |users: &str| {
        let more = [
            ("other/build.gradle", users),
            (
                "buildSrc/src/main/groovy/conv.gradle",
                "subprojects { dependencies.add('api', d) }\n",
            ),
        ];
        svc_noted("", "", &more)
    };
    assert!(!conv("plugins { id 'conv' }\n"));
    assert!(svc_noted(
        "plugins { id 'conv' }\n",
        "",
        &[(
            "buildSrc/src/main/groovy/conv.gradle",
            "subprojects { dependencies.add('api', d) }\n",
        )]
    ));
    for s in [
        "rootProject.subprojects.each { it.dependencies.add('api', d) }\n",
        "rootProject.subprojects.each { it.with { dependencies.add('api', d) } }\n",
        "rootProject.subprojects.each { it.afterEvaluate { dependencies.add('api', d) } }\n",
        "rootProject.subprojects { if (x) { dependencies.add('api', d) } }\n",
        "rootProject.subprojects.each { with(it) { dependencies.add('api', d) } }\n",
    ] {
        assert!(svc_noted("", "", &[("other/build.gradle", s)]), "{s}");
    }
    // A path is one below the project that says it.
    let files = [
        ("settings.gradle", "include 'a', 'a:b', 'b'\n"),
        ("build.gradle", ""),
        (
            "a/build.gradle",
            "project('b').dependencies.add('api', d)\n",
        ),
        ("a/b/build.gradle", ""),
        ("b/build.gradle", ""),
    ]
    .map(|(p, t)| (p.to_string(), t.to_string()));
    let notes = notes_of(&files);
    assert!(notes.iter().any(|n| n == "a/b/build.gradle"), "{notes:?}");
}

/// Whether the script `s` of the only project is noted.
fn noted(kotlin: bool, s: &str) -> bool {
    let path = if kotlin {
        "build.gradle.kts"
    } else {
        "build.gradle"
    };
    !notes_of(&[(path.to_string(), s.to_string())]).is_empty()
}

/// What cannot add a dependency is not noted.
#[test]
fn what_only_reads_is_not_noted() {
    let (groovy, kts) = (false, true);
    for (kotlin, s) in [
        (
            groovy,
            "configurations.runtimeClasspath.collect { it.isDirectory() ? it : zipTree(it) }\n",
        ),
        (
            groovy,
            "from { configurations.runtimeClasspath.collect { File f -> f.isDirectory() ? f : zipTree(f) } }\n",
        ),
        (
            groovy,
            "configurations['own'].findAll { it.name.endsWith('jar') }.each { f(it) }\n",
        ),
        (
            groovy,
            "configurations.getByName('own').each { copyIt(it) }\n",
        ),
        (
            kts,
            "configurations.runtimeClasspath.get().map { if (it.isDirectory) it else zipTree(it) }\n",
        ),
        (
            kts,
            "configurations.runtimeClasspath.get().filter { it.exists() }.map { unpack(it) }\n",
        ),
        (
            groovy,
            "configurations.all { Configuration c -> println c.name }\n",
        ),
        (
            groovy,
            "configurations.all { Configuration c ->\n    c.canBeResolved = false\n}\n",
        ),
        (
            groovy,
            "configurations { all { Configuration c -> c.transitive = false } }\n",
        ),
        (
            groovy,
            "dependencies { if (plugins.hasPlugin(\"x\")) { api 'g:a:1' } }\n",
        ),
        (
            groovy,
            "dependencies { if (project.pluginManager.hasPlugin('x')) { api 'g:a:1' } }\n",
        ),
        (
            groovy,
            "dependencies { if (GradleVersion.current() >= GradleVersion.version('8')) { api 'g:a:1' } }\n",
        ),
        (
            groovy,
            "dependencies { if (Os.isFamily(Os.FAMILY_MAC)) { api 'g:a:1' } }\n",
        ),
        (
            groovy,
            "dependencies { if (org.apache.tools.ant.taskdefs.condition.Os.isFamily('mac')) { api 'g:a:1' } }\n",
        ),
        (
            groovy,
            "dependencies { if (JavaVersion.current().isCompatibleWith(JavaVersion.toVersion(11))) { api 'g:a:1' } }\n",
        ),
        (
            kts,
            "dependencies { if (chain.canCompileOrRun(JavaLanguageVersion.of(11))) { api(\"g:a:1\") } }\n",
        ),
        (
            kts,
            "dependencies { if (Math.max(1, 2) > 1) { api(\"g:a:1\") } }\n",
        ),
    ] {
        assert!(!noted(kotlin, s), "{s}");
    }
    // The filter of a jar, set up in a closure of its own, is for no project.
    let filter = "tasks.named('shadowJar').configure {\n    dependencies { exclude(dependency('a:.*')) }\n}\n";
    let more = [("other/build.gradle", filter)];
    assert_eq!(told("", "", &more).1, [""; 0]);
    // The build is what this closure gets, so its names are the script's.
    let later = "gradle.projectsEvaluated { dependencies { api 'g:a:1' } }\n";
    assert_eq!(told("", "", &[("other/build.gradle", later)]).1, [""; 0]);
    let each = "gradle.beforeProject { dependencies { api 'g:a:1' } }\n";
    assert!(svc_noted("", "", &[("other/build.gradle", each)]));
    // The list of projects is not read, so any project can be in it.
    let list = "configure(libraries) { dependencies { api 'g:a:1' } }\n";
    assert!(svc_noted(list, "", &[]));
    assert!(svc_noted("", "", &[("other/build.gradle", list)]));
    // What looks like it and may add one.
    for (kotlin, s) in [
        (groovy, "configurations.all { it.more(d) }\n"),
        (
            groovy,
            "configurations.all { Configuration c -> c.more(d) }\n",
        ),
        (
            groovy,
            "configurations.all { Configuration c -> more(d) }\n",
        ),
        (
            groovy,
            "configurations.matching { x }.each { it.more(d) }\n",
        ),
        (groovy, "configurations.findAll { x }.each { it.more(d) }\n"),
        (groovy, "configurations.each { it.more(d) }\n"),
        (groovy, "configurations.named('own') { it.more(d) }\n"),
        (groovy, "configurations.runtimeClasspath { more(d) }\n"),
        (groovy, "configurations.runtimeClasspath.with { more(d) }\n"),
        (
            groovy,
            "configurations.runtimeClasspath.collect { configurations.own.more(d) }\n",
        ),
        (
            groovy,
            "configurations.runtimeClasspath.collect { dependencies.add('api', d) }\n",
        ),
        (kts, "configurations.runtimeClasspath.map { it.more(d) }\n"),
        (kts, "configurations.named(\"own\").map { it.more(d) }\n"),
        (groovy, "dependencies { if (Os.isFamily(delegate)) { } }\n"),
        (groovy, "dependencies { Os.with(adder) }\n"),
        (groovy, "dependencies { Left.hasPlugin(d) }\n"),
        (groovy, "dependencies { if (Os.isFamily(shade(d))) { } }\n"),
        (
            groovy,
            "def hasPlugin(x) { more x }\ndependencies { hasPlugin(d) }\n",
        ),
        (
            groovy,
            "class Os { static f(h) { h.add('api', d) } }\ndependencies { Os.f(it) }\n",
        ),
    ] {
        assert!(noted(kotlin, s), "{s}");
    }
}

/// `source` is a file of `buildSrc`, `script` that of `svc`.
fn with_logic(source: &str, script: &str) -> bool {
    let files = [
        ("settings.gradle.kts", "include(\":svc\")\n"),
        ("buildSrc/build.gradle.kts", "plugins { `kotlin-dsl` }\n"),
        ("buildSrc/src/main/kotlin/Left.kt", source),
        ("svc/build.gradle.kts", script),
    ]
    .map(|(p, t)| (p.to_string(), t.to_string()));
    notes_of(&files).iter().any(|n| n == "svc/build.gradle.kts")
}

/// An operator, an infix function and a property run code like a call.
#[test]
fn what_the_build_defines_without_a_call_is_noted() {
    let body = "{ project.dependencies.add(\"api\", \"org.ex:left:1\") }";
    for (source, script) in [
        ("operator fun Project.unaryPlus() @", "+project\n"),
        (
            "operator fun String.unaryPlus() @",
            "dependencies { +\"org.ex:left:1\" }\n",
        ),
        ("operator fun Project.unaryMinus() @", "-project\n"),
        ("operator fun Project.not() @", "!project\n"),
        ("operator fun Project.plus(x: Any) @", "project + d\n"),
        ("operator fun Project.minus(x: Any) @", "project - d\n"),
        ("operator fun Project.times(x: Any) @", "project * d\n"),
        ("operator fun Project.div(x: Any) @", "project / d\n"),
        ("operator fun Project.rem(x: Any) @", "project % d\n"),
        (
            "operator fun Project.plusAssign(x: Any) @",
            "project += d\n",
        ),
        (
            "operator fun Project.minusAssign(x: Any) @",
            "project -= d\n",
        ),
        (
            "operator fun Project.timesAssign(x: Any) @",
            "project *= d\n",
        ),
        ("operator fun Project.inc(): Project @", "project++\n"),
        ("operator fun Project.dec(): Project @", "project--\n"),
        ("operator fun Project.rangeTo(x: Any) @", "project..d\n"),
        ("operator fun Project.rangeUntil(x: Any) @", "project..<d\n"),
        (
            "operator fun Project.contains(x: Any): Boolean @",
            "d in project\n",
        ),
        (
            "operator fun Project.compareTo(x: Any): Int @",
            "project < d\n",
        ),
        ("operator fun Project.get(x: Any) @", "project[d]\n"),
        (
            "operator fun Project.set(x: Any, y: Any) @",
            "project[d] = e\n",
        ),
        ("operator fun Project.invoke(x: Any) @", "project(d)\n"),
        (
            "operator fun Project.iterator(): Iterator<Any> @",
            "for (d in project) { }\n",
        ),
        (
            "operator fun Project.component1(): Any @",
            "val (d) = project\n",
        ),
        (
            "operator fun Project.getValue(x: Any, y: Any): Any @",
            "val d by project\n",
        ),
        (
            "operator fun Project.provideDelegate(x: Any, y: Any): Any @",
            "val d by project\n",
        ),
        ("infix fun Project.shade(x: Any) @", "project shade d\n"),
        (
            "infix fun Project.shade(x: Any) @",
            "dependencies { project shade d }\n",
        ),
        ("val Project.addsLeft: Unit get() @", "addsLeft\n"),
        (
            "val Project.addsLeft: Unit\n    get() @",
            "project.addsLeft\n",
        ),
        ("val Project.addsLeft get() @", "val d = addsLeft\n"),
        (
            "var Project.left: String\n    get() = \"\"\n    set(v) @",
            "left = \"1\"\n",
        ),
        ("val <T : Project> T.addsLeft: Unit get() @", "addsLeft\n"),
        (
            "val addsLeft: Project.() -> Unit = @",
            "project.run(addsLeft)\n",
        ),
        ("internal val Project.addsLeft: Unit get() @", "addsLeft\n"),
    ] {
        let source = format!("{}\n", source.replace('@', body));
        assert!(with_logic(&source, script), "{source}{script}");
        assert!(!with_logic(&source, "val x = \"y\"\n"), "{source}");
    }
    // A constant beside code that adds is only a value.
    let consts = format!("const val V = \"1\"\nval W = \"2\"\nval N = 3\nfun Project.f() {body}\n");
    assert!(!with_logic(&consts, "println(V + W + N)\n"));
    assert!(with_logic(&consts, "f()\n"));
    // In a block, one that is defined nowhere that is read.
    for s in [
        "+libs.left",
        "-libs.left",
        "!libs.left",
        "println(1); +libs.left",
        "if (x) +libs.left",
        "if (x) { +libs.left }",
        "this shade libs.left",
        "libs.left shade \"api\"",
        "\"org.ex:left:1\" on \"api\"",
        "libs.left() on api",
        "val d = this shade libs.left",
    ] {
        assert!(
            noted(true, &format!("dependencies {{\n    {s}\n}}\n")),
            "{s}"
        );
    }
    for s in [
        "val n = -1",
        "val m = mapOf(\"a\" to \"b\")",
        "for (i in 1 until 3 step 2) { }",
        "if (x !in y) { api(\"g:a:1\") }",
        "if (!x) { api(\"g:a:1\") }",
        "if (a is String && !b) { api(\"g:a:1\") }",
        "val s = \"a\" +\n        \"b\"",
        "val s = \"a\"\n        .trim()",
        "val b = x as String",
        "val c = if (x) \"a\" else \"b\"",
        "api(\"g:a:\" + \"b\")",
        "val e = (1 shl 2) or 3",
        "try { } finally { }",
    ] {
        assert!(
            !noted(true, &format!("dependencies {{\n    {s}\n}}\n")),
            "{s}"
        );
    }
}
