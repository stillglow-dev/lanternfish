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

/// The root script, that of `svc`, and more files.
type Build = (
    &'static str,
    &'static str,
    &'static [(&'static str, &'static str)],
);

const NAME: &str = "dependencies { api \"org.ex:left_$sv:1\" }\n";
const VERSION: &str = "dependencies { api \"org.ex:left:$sv\" }\n";

/// `(root script, svc script, more files)` in which `sv` can have more than
/// one value where `svc` uses it.
const UNCERTAIN: &[Build] = &[
    ("if (x) { ext.sv='2.12' } else { ext.sv='2.13' }\n", "", &[]),
    ("ext.sv = f()\next.sv = '2.12'\n", "", &[]),
    ("ext.sv = '2.12'\next.set('sv', '2.13')\n", "", &[]),
    ("ext { set('sv', '2.12') }\next['sv'] = '2.13'\n", "", &[]),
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
        &[("other/build.gradle", "rootProject.ext.set('sv', '2.13')\n")],
    ),
];

/// One value that is read for a version, where a name says that it can have
/// another one.
const CERTAIN_IN_ROWS: &[Build] = &[
    ("ext.sv = '2.12'\nsetProperty('sv', '2.13')\n", "", &[]),
    // `:other` comes before `:svc`.
    (
        "ext.sv = '2.12'\n",
        "",
        &[(
            "other/build.gradle",
            "project(':svc') { ext.sv = '2.13' }\n",
        )],
    ),
];

/// The same for a value that a convention script or the root script gives
/// beside another source.
const UNCERTAIN_BESIDE: &[Build] = &[
    (
        "",
        "plugins { id 'conv' }\n",
        &[
            ("gradle.properties", "sv=2.12\n"),
            ("buildSrc/src/main/groovy/conv.gradle", "ext.sv = '2.13'\n"),
        ],
    ),
    (
        "ext.sv = '2.13'\n",
        "plugins { id 'conv' }\n",
        &[(
            "buildSrc/src/main/groovy/conv.gradle",
            "ext.sv = '2.12'\next.sv = '2.13'\n",
        )],
    ),
    (
        "ext.sv = '2.12'\n",
        "",
        &[("other/build.gradle", "rootProject.ext?.sv = '2.13'\n")],
    ),
];

/// The same for one value.
const CERTAIN: &[Build] = &[
    ("ext.sv='2.13'\n", "", &[]),
    ("ext { sv = '2.13' }\n", "", &[]),
    ("ext.sv='2.13'; ext.sv='2.13'; x\n", "", &[]),
    ("ext.sv='2.13'\next.set('sv', '2.13')\n", "", &[]),
    ("if (x) { ext.sv='2.13' } else { ext.sv='2.13' }\n", "", &[]),
    ("if (x) { ext.sv='2.13' }\n", "", &[]),
    ("", "def base = '2.13'\ndef sv = base\n", &[]),
    ("ext.sv='2.12'\n", "ext.sv='2.13'\n", &[]),
    ("", "ext.sv='2.13'\n", &[("gradle.properties", "sv=2.12\n")]),
    ("", "", &[("gradle.properties", "sv=2.13\n")]),
    // A variable of the root script is not seen in another.
    (
        "def sv = '2.12'\n",
        "",
        &[("gradle.properties", "sv=2.13\n")],
    ),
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
    for (root, svc, more) in UNCERTAIN.iter().chain(UNCERTAIN_BESIDE) {
        let of = format!("{root}---\n{svc}--- {more:?}");
        assert!(svc_noted(root, &format!("{svc}{NAME}"), more), "{of}");
        let (rows, _) = told(root, &format!("{svc}{VERSION}"), more);
        let rows: Vec<_> = rows.iter().filter(|r| r.0 == "org.ex:left").collect();
        let [(_, _, false)] = rows.as_slice() else {
            panic!("{of}: {rows:?}");
        };
    }
    for (root, svc, more) in CERTAIN_IN_ROWS {
        assert!(svc_noted(root, &format!("{svc}{NAME}"), more), "{root}");
        let (rows, _) = told(root, &format!("{svc}{VERSION}"), more);
        let of = rows.iter().find(|r| r.0 == "org.ex:left").unwrap();
        assert_eq!((of.1.as_deref(), of.2), (Some("2.13"), true), "{root}");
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

/// A script that is noted for another reason is so once.
#[test]
fn a_script_is_noted_once() {
    let two = "if (x) { ext.sv = '2.12' } else { ext.sv = '2.13' }\n";
    for more in ["", "dependencies.add('api', d)\n"] {
        let files = [
            ("settings.gradle", "include 'svc'\n".to_string()),
            ("build.gradle", two.to_string()),
            ("svc/build.gradle", format!("{more}{NAME}{NAME}")),
        ]
        .map(|(p, t)| (p.to_string(), t));
        assert_eq!(notes_of(&files), ["svc/build.gradle"], "{more}");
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
        "dependencies { for (sv in ['1']) {\n    y\n    api \"org.ex:left:$sv\" } }\n",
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
    let copy = "subprojects { ext.v = rootProject.v; y }\n";
    assert!(of(&format!("{map}{copy}"))[0].2);
    for more in [
        "v.left = '3'\n",
        "v['left'] = '3'\n",
        "v.put('left', '3')\n",
    ] {
        let of = &of(&format!("{map}{more}"))[0];
        assert_eq!((of.1.as_deref(), of.2), (Some("3"), true), "{more}");
    }
    let more = "v += [left: '3']\n";
    assert!(!of(&format!("{map}{more}"))[0].2, "{more}");
}

/// The same in Kotlin, where `f(x = y)` names an argument.
#[test]
fn a_value_of_a_kotlin_script_is_certain_or_said_not_to_be() {
    let run = |s: &str| {
        let s = format!("{s}\ndependencies {{ api(\"org.ex:left:$sv\") }}\n");
        let files = [("build.gradle.kts".to_string(), s)];
        let out = parse_all(&files, &[]);
        out.dependencies[0].constraint.as_ref().unwrap().parsed
    };
    for (s, want) in [
        ("val sv = \"1\"", true),
        ("val sv = \"1\"\nf(sv = \"2\")\ng(1, sv = \"3\")", true),
        ("var sv = \"1\"\nif (x) { sv = \"2\" }", false),
        ("extra[\"sv\"] = \"1\"", true),
        ("extra[\"sv\"] = \"1\"\nextra[\"sv\"] = \"2\"", false),
        ("extra.set(\"sv\", \"1\")", true),
        ("val sv by extra(\"1\")", true),
        ("val sv by extra(\"1\")\nextra[\"sv\"] = \"2\"", false),
    ] {
        assert_eq!(run(s), want, "{s}");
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
        // Which of the projects it is is not known.
        "project(\":$n\") { dependencies { api 'org.ex:left:1' } }\n",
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
        "x(project(':svc'), y)\n",
        "x { y }\nrootProject.subprojects.each { dependencies.add('api', it) }\n",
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
    // More uses of scripts than are followed can lead anywhere.
    let far = |n: usize| {
        let many = "apply from: 'a.gradle'\n".repeat(n);
        let more = [
            ("other/build.gradle", many.as_str()),
            (
                "other/a.gradle",
                "project(':other').dependencies.add('api', d)\n",
            ),
        ];
        svc_noted("", "", &more)
    };
    assert!(!far(super::gradle::MAX_FOLLOWED));
    assert!(far(super::gradle::MAX_FOLLOWED + 1));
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
    let given = "subprojects { xs.configure { dependencies { api 'g:a:1' } } }\n";
    assert_eq!(told(given, "", &[]).0.len(), 1);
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

/// Whether the settings script `s` is noted.
fn settings_noted(s: &str) -> bool {
    !notes_of(&[("settings.gradle".to_string(), s.to_string())]).is_empty()
}

/// Every word of a list has its effect: `@` stands for one of `words` in the
/// script, which is noted or not.
type Row = (&'static str, &'static str, bool);

fn check(kotlin: bool, rows: &[Row]) {
    let all = rows.iter().flat_map(|(words, script, want)| {
        let words = words.split_whitespace();
        words.map(move |w| (script.replace('@', w), *want))
    });
    check_each(all.map(|(s, want)| (kotlin, s, want)));
}

/// Every script that is noted and should not be, or the other way round.
fn check_each(scripts: impl Iterator<Item = (bool, String, bool)>) {
    let wrong = scripts.filter(|(kotlin, s, want)| noted(*kotlin, s) != *want);
    let wrong: Vec<String> = wrong.map(|(_, s, want)| format!("{want}: {s}")).collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The lists of [`super::gradle::rule`].
#[test]
fn every_word_of_the_rule_has_its_effect() {
    check(
        false,
        &[
            // Functions that only make or read a value, and a class of them.
            (
                "arrayOf because canCompileOrRun capitalize check compareTo contains containsKey \
                 current emptyList endsWith enforcedPlatform environmentVariable equals error \
                 exclude exists file fileTree files findBundle findLibrary findPlugin findProject \
                 findProperty findVersion format get getOrElse getOrNull getProperty getenv \
                 gradleApi gradleProperty gradleTestKit hasPlugin hasProperty isEmpty isNotEmpty \
                 kotlin listOf localGroovy mapOf matches mutableListOf platform print println \
                 project property replace require requireNotNull setOf size split startsWith \
                 substring systemProperty testFixtures toBoolean toInt toInteger toLowerCase \
                 toString toUpperCase trim uppercase lowercase variantOf zipTree",
                "dependencies {\n    def d = @(y)\n}\n",
                false,
            ),
            ("shade", "dependencies {\n    def d = @(y)\n}\n", true),
            (
                "Boolean File GradleVersion Integer JavaLanguageVersion JavaVersion Math \
                 OperatingSystem Os String System",
                "dependencies {\n    def d = @.more(y)\n}\n",
                false,
            ),
            ("Left", "dependencies {\n    def d = @.more(y)\n}\n", true),
            (
                "artifactTypes attributesSchema components constraints logger modules providers",
                "dependencies {\n    def d = @.more(y)\n}\n",
                false,
            ),
            (
                "ext extra",
                "dependencies {\n    def d = @.has(y)\n}\n",
                false,
            ),
            ("ext extra", "dependencies {\n    @.set('a', y)\n}\n", false),
            // A closure that is run, and one whose value is wanted.
            (
                "afterEvaluate all also any apply collect configureEach each eachWithIndex filter \
                 filterNot find findAll flatMap forEach forEachIndexed ifPresent let map none \
                 onEach orElseGet repeat run tap use with withId withPlugin withType",
                "dependencies {\n    def d = x.@ { println(1) }\n}\n",
                false,
            ),
            (
                "shade",
                "dependencies {\n    def d = x.@ { println(1) }\n}\n",
                true,
            ),
            (
                "any collect filter filterNot find findAll flatMap let map none orElseGet",
                "dependencies {\n    def d = x.@ { it.name }\n}\n",
                false,
            ),
            (
                "each with",
                "dependencies {\n    def d = x.@ { it.name }\n}\n",
                true,
            ),
            (
                "any collect filter filterNot find findAll flatMap let map none orElseGet",
                "dependencies {\n    def d = x.@ { !it.name }\n}\n",
                false,
            ),
            (
                "artifactTypes attributesSchema components constraints dependencySet modules \
                 registerTransform",
                "dependencies {\n    @ { more(y) }\n}\n",
                false,
            ),
            // The options of a declaration, and only there.
            (
                "addArtifact artifact attribute attributes capabilities copy \
                 doNotEndorseStrictVersions endorseStrictVersions named prefer reject rejectAll \
                 requireCapabilities requireCapability requireFeature strictly version",
                "dependencies {\n    api('g:b:1') { @(y) }\n}\n",
                false,
            ),
            (
                "addArtifact artifact attribute attributes capabilities copy \
                 doNotEndorseStrictVersions endorseStrictVersions named prefer reject rejectAll \
                 requireCapabilities requireCapability requireFeature strictly",
                "dependencies {\n    def d = @(y)\n}\n",
                true,
            ),
            // What a dependency handler and a set of dependencies give.
            (
                "all any artifactTypes asMap attributesSchema collect components configureEach \
                 constraints contains createArtifactResolutionQuery dependency each \
                 enforcedPlatform ext extensions extra filter find findAll first forEach gradleApi \
                 gradleTestKit isEmpty iterator kotlin localGroovy map matching modules none \
                 platform project registerTransform remove removeAll removeIf size stream \
                 testFixtures toList toSet toString variantOf withType",
                "def d = configurations.api.dependencies.@(y)\n",
                false,
            ),
            (
                "add addAll addLater shade",
                "def d = configurations.api.dependencies.@(y)\n",
                true,
            ),
            // A function that names a package.
            (
                "belongsTo capability dependency force group include ktlint module prefer relocate \
                 replacedBy requireCapability strictly substitute using withCapability withModule \
                 because exclude require",
                "x { @ 'org.ex:left:1' }\n",
                false,
            ),
            ("shade", "x { @ 'org.ex:left:1' }\n", true),
            ("shade", "x { @ 'org.ex:left:1': y }\n", false),
            // The names of configurations.
            (
                "annotationProcessor api compileOnly compileOnlyApi coreLibraryDesugaring \
                 developmentOnly implementation kapt ksp providedCompile providedRuntime \
                 runtimeOnly testAndDevelopmentOnly testCompile testRuntime testApi \
                 testAnnotationProcessor testCompileOnly testCompileOnlyApi testImplementation \
                 testRuntimeOnly kaptTest kspTest",
                "x.@(libs.left)\n",
                true,
            ),
            ("gradleApi Api kaptain test left", "x.@(libs.left)\n", false),
            ("classpath compile provided runtime", "x.@('a:b')\n", true),
            ("classpath compile provided runtime", "x.@(y.z)\n", false),
            // What makes a dependency, called and in a string.
            (
                "dependencies getDependencies defaultDependencies withDependencies \
                 dependencyFactory getDependencyFactory dependencyCollector DependencyFactory \
                 DependencyHandler DependencyHandlerScope",
                "x = y.@.more(z)\n",
                true,
            ),
            (
                "dependencies getDependencies defaultDependencies withDependencies \
                 dependencyFactory getDependencyFactory dependencyCollector DependencyFactory \
                 detachedConfiguration DependencyHandler",
                "x = \"${y.@('a')}\"\n",
                true,
            ),
            (
                "detachedConfiguration invokeMethod mavenBom",
                "x.@(y)\n",
                true,
            ),
            (
                "detachedConfiguration invokeMethod mavenBom",
                "x.@()\n",
                false,
            ),
            ("evaluate", "@()\n", false),
            // `add` with two arguments, of what takes dependencies.
            ("add addProvider", "x.@(y, z)\n", true),
            ("add addProvider", "x.@(y)\ng a, b\n", false),
            ("add addProvider", "x { y.@ z }\ng a, b\n", false),
            ("add addProvider", "x.@(y, )\n", false),
            ("add", "x.@(a.b.c.d.e.f.g.h.i, y)\n", true),
            (
                "artifacts extensions args compilerArgs",
                "@.add(y, z)\n",
                false,
            ),
            // Words that are no call, and those that define a name.
            (
                "as assert boolean case catch class const def default do extends final \
                 finally for fun if implements import in instanceof int is lateinit object \
                 package private public return static switch throw throws try val var void when \
                 while",
                "dependencies {\n    if (x) @ libs\n}\n",
                false,
            ),
            ("shade", "dependencies {\n    if (x) @ libs\n}\n", true),
            (
                "fun def val var class void task new",
                "@ implementation(n) { x }\n",
                false,
            ),
            ("x.y =", "@ implementation(n) { x }\n", true),
            ("else", "dependencies {\n    if (a) x @ { }\n}\n", false),
            (
                "in as is instanceof",
                "dependencies {\n    def d = x @ y\n}\n",
                false,
            ),
            ("on", "dependencies {\n    def d = x @ y\n}\n", true),
            (
                "break continue true false null",
                "dependencies {\n    @\n}\n",
                false,
            ),
            // Given the project or its handler.
            (
                "this delegate owner project it",
                "dependencies {\n    def d = new Left(@)\n}\n",
                true,
            ),
            (
                "this delegate owner project",
                "dependencies {\n    def d = x.file(@)\n    def e = 1\n}\n",
                true,
            ),
            (
                "this delegate owner project",
                "dependencies {\n    def d = x.file(@, y)\n}\n",
                true,
            ),
            (
                "x.this x.it left",
                "dependencies {\n    def d = new Left(@)\n}\n",
                false,
            ),
            // The head of these is no value that is called.
            (
                "if for while when switch",
                "dependencies {\n    @ (x) (y).each { println(1) }\n}\n",
                false,
            ),
            (
                "(x)",
                "dependencies {\n    @ (y).each { println(1) }\n}\n",
                true,
            ),
            // A block of configurations that names none.
            (
                "all configureEach each create register",
                "configurations { @ { } }\nx.@(libs.a)\n",
                false,
            ),
            // No type before the name: it is no variable of the script.
            (
                "else return",
                "dependencies {\n    if (x) { } @ left = libs.left\n}\n",
                true,
            ),
            (
                "in",
                "dependencies {\n    def b = x @ left; left = libs.left\n}\n",
                true,
            ),
        ],
    );
    check(
        true,
        &[
            (
                "and by downTo or shl shr step to until ushr xor in is as",
                "dependencies {\n    val d = a @ b\n}\n",
                false,
            ),
            ("on shade", "dependencies {\n    val d = a @ b\n}\n", true),
            (
                "a \"a\" 1 a() a[0] a{}",
                "dependencies {\n    val d = @ on b\n}\n",
                true,
            ),
            (
                "b \"b\" 1 (b)",
                "dependencies {\n    val d = a on @\n}\n",
                true,
            ),
            (
                "println ::println",
                "dependencies {\n    val d = 1; @\n}\n",
                true,
            ),
        ],
    );
    for (word, script) in [
        ("library", "library('a', 'g:a:1')"),
        ("bundle", "bundle('a', ['b'])"),
        ("alias", "alias('a').to(x)"),
    ] {
        let s = |s: &str| {
            format!("dependencyResolutionManagement {{ versionCatalogs {{ libs {{ {s} }} }} }}\n")
        };
        assert!(settings_noted(&s(script)), "{word}");
        assert!(!settings_noted(&s("version('a', '1')")));
    }
}

/// One thing of the rule each.
#[test]
fn each_part_of_the_rule_has_its_effect() {
    let long = |n: usize| "a, ".repeat(n / 2);
    let more = format!("dependencies {{\n    def d = new Left({}b)\n}}\n", long(40));
    let less = format!("dependencies {{\n    def d = new Left({}b)\n}}\n", long(20));
    let scripts = [
        // More arguments than are looked at can hold the handler.
        (false, more.as_str(), true),
        (false, less.as_str(), false),
        // `group:artifact:version:classifier` at most.
        (false, "x 'org.ex:left:1:all'\n", true),
        (false, "x 'org.ex:left:1:all:y'\n", false),
        // A reference to a function, by `.&` and by `::`.
        (false, "def f = this.&api\n", true),
        (false, "def f = a & api\n", false),
        (false, "def f = this::api\n", true),
        (false, "def f = [a:api]\n", false),
        (false, "dependencies {\n    def f = this.&shade\n}\n", true),
        (
            false,
            "dependencies {\n    def f = String.&trim\n}\n",
            false,
        ),
        (false, "dependencies {\n    def f = a & shade\n}\n", false),
        // A comparison is no declaration of a variable.
        (false, "dependencies {\n    def b = shade x == y\n}\n", true),
        (false, "dependencies {\n    Left x = y\n}\n", false),
        // A `/string/` is an argument.
        (false, "dependencies {\n    def d = shade /x/\n}\n", true),
        // What a chain hangs on, over `!!`, an index and a call.
        (true, "dependencies {\n    logger!!.more(y)\n}\n", false),
        (true, "dependencies {\n    logger[0].more(y)\n}\n", false),
        // A name with a value: a variable of the script.
        (
            true,
            "val left: Any\ndependencies {\n    left = libs.left\n}\n",
            false,
        ),
        (
            false,
            "Object left; dependencies {\n    left = libs.left\n}\n",
            false,
        ),
        (false, "dependencies {\n    left = libs.left\n}\n", true),
        // A closure that is kept, and a comparison with one.
        (
            false,
            "left = { x }\ndependencies {\n    \"${left(1)}\"\n}\n",
            false,
        ),
        (
            false,
            "def d = left == { x }\ndependencies {\n    def e = \"${left(1)}\"\n}\n",
            true,
        ),
        // The function of a type: `fun Project.f(`.
        (
            true,
            "fun a.b.Left.files(x: Any) { }\ndependencies {\n    files(x)\n}\n",
            true,
        ),
        // Two closures of a declaration, and one of the line after it.
        (
            false,
            "dependencies {\n    api 'g:a:1', { version { strictly '1' } }\n}\n",
            false,
        ),
        (
            false,
            "dependencies {\n    api('g:a:1')\n    x({ version { strictly '1' } })\n}\n",
            true,
        ),
        // A name that is a statement goes on with a dot on the next line.
        (
            false,
            "dependencies {\n    x\n        .y()\n    def d = 1\n}\n",
            true,
        ),
        (
            false,
            "dependencies {\n    logger\n        .info('x')\n}\n",
            false,
        ),
        // An object that is written there has code of its own.
        (
            false,
            "dependencies {\n    def d = new Left { more(y) }\n}\n",
            true,
        ),
        (false, "dependencies {\n    def d = new Left\n}\n", false),
        // A block that ends, and a list.
        (
            false,
            "configurations { left }\nright\nx.right(libs.a)\n",
            false,
        ),
        (
            false,
            "x [dependencies { api 'g:a:1' }]\ny(libs.left)\n",
            true,
        ),
        (
            false,
            "dependencies {\n    def d = [1]\n}\nshade(libs.a)\n",
            false,
        ),
        (false, "dependencies {\n    if (a) Left x = y\n}\n", false),
        (false, "dependencies {\n    if (a) Left x == y\n}\n", true),
        (
            true,
            "dependencies {\n    val d = listOf(1) on b\n}\n",
            true,
        ),
        (
            true,
            "dependencies {\n    if (x) a\n    for (y in z) b\n}\n",
            false,
        ),
        (
            false,
            "dependencies {\n    registerTransform(Unzip) { more(y) }\n}\n",
            false,
        ),
        (false, "dependencies {\n    println(left = y)\n}\n", false),
        (
            false,
            "dependencies {\n    xs.each { -> println(1) }\n}\n",
            false,
        ),
        (
            false,
            "dependencies {\n    def d = new Left { println(1) }\n}\n",
            true,
        ),
        // The parameters of a function, and what comes after them.
        (
            false,
            "def n = 'a'\nString f(n) = y\ndependencies { api \"g:$n:1\" }\n",
            true,
        ),
        (
            false,
            "def n = 'a'\nString f(m) = n\ndependencies { api \"g:$n:1\" }\n",
            false,
        ),
        // A sign before a number, an arrow, and a value that is wanted.
        (true, "dependencies {\n    -1\n}\n", false),
        (true, "dependencies {\n    -x\n}\n", true),
        (
            true,
            "dependencies {\n    val f = xs.filter { !it.x }\n}\n",
            false,
        ),
        (true, "dependencies {\n    xs.forEach { !it.x }\n}\n", true),
    ];
    check_each(scripts.into_iter().map(|(k, s, w)| (k, s.to_string(), w)));
}

/// The lists of [`super::gradle::places`].
#[test]
fn every_word_of_the_places_has_its_effect() {
    check(
        false,
        &[
            // Blocks for the project of the script.
            (
                "afterEvaluate also beforeEvaluate buildscript each eachWithIndex forEach \
                 forEachIndexed ifPresent let onEach projectsEvaluated repeat times withId \
                 withPlugin apply run tap with finally try do else dependencyManagement kotlin \
                 sourceSets",
                "@ { dependencies { api 'g:a:1' } }\n",
                false,
            ),
            (
                "for if switch when while catch",
                "@ (x) { dependencies { api 'g:a:1' } }\n",
                false,
            ),
            ("thing", "@ { dependencies { api 'g:a:1' } }\n", true),
            (
                "allprojects subprojects configure(subprojects) project(':a')",
                "@ { dependencies { api 'g:a:1' } }\n",
                false,
            ),
            (
                "withId withPlugin",
                "xs[0].plugins.@('x') { dependencies { api 'g:a:1' } }\n",
                true,
            ),
            // The same after a word that is no type.
            (
                "else do return in by to",
                "x @ afterEvaluate { dependencies { api 'g:a:1' } }\n",
                false,
            ),
            (
                "def String",
                "x; @ afterEvaluate { dependencies { api 'g:a:1' } }\n",
                true,
            ),
            // In a block of configurations these change nothing.
            (
                "catch for if switch when while",
                "configurations { @ (x) { more(y) } }\n",
                true,
            ),
            (
                "do else finally try",
                "configurations { @ { more(y) } }\n",
                true,
            ),
            // Methods of a configuration, what it leads to, and its files.
            (
                "add addAll all any collect configure configureEach consumable contains copy \
                 copyRecursive create creating dependencyScope disableConsistentResolution each \
                 empty extendsFrom filter find findAll findByName flatMap forEach get getAt \
                 getByName getName getting isCanBeConsumed isCanBeResolved map matching \
                 maybeCreate named register registering remove resolvable set setCanBeConsumed \
                 setCanBeDeclared setCanBeResolved setDescription setExtendsFrom setFrom \
                 setTransitive setVisible shouldResolveConsistentlyWith whenObjectAdded withType",
                "configurations.api.@(x)\n",
                false,
            ),
            ("shade", "configurations.api.@(x)\n", true),
            (
                "allArtifacts artifacts asFileTree asPath attributes elements exclude files \
                 getAttributes getIncoming getOutgoing getResolutionStrategy incoming name \
                 outgoing resolutionStrategy resolve resolvedConfiguration singleFile",
                "configurations.api.@.more(x)\n",
                false,
            ),
            (
                "allArtifacts artifacts asFileTree asPath attributes elements exclude files \
                 getAttributes getIncoming getOutgoing getResolutionStrategy incoming name \
                 outgoing resolutionStrategy resolve resolvedConfiguration singleFile",
                "configurations.api { @ { more(x) } }\n",
                false,
            ),
            (
                "any collect each every filter find findAll flatMap forEach map none",
                "configurations.own.@ { more(it) }\n",
                false,
            ),
            (
                "all with matching",
                "configurations.own.@ { more(it) }\n",
                true,
            ),
            (
                "file fileTree files tarTree tasks zipTree",
                "configurations.api { def d = @('a').each { more(x) } }\n",
                false,
            ),
            (
                "xs",
                "configurations.api { def d = @('a').each { more(x) } }\n",
                true,
            ),
            (
                "println print logger.info",
                "configurations.api { @(x) }\n",
                false,
            ),
            // Test suites.
            (
                "dependencies sources targets",
                "testing { suites { test { @ { } } } }\n",
                false,
            ),
            (
                "description testType",
                "testing { suites { test { @ = 'x' } } }\n",
                false,
            ),
            ("shade", "testing { suites { test { @ = 'x' } } }\n", true),
            (
                "all configureEach existing getByName getting matching named withType",
                "testing { suites { @('x') { } } }\n",
                false,
            ),
            (
                "all configureEach existing getByName getting matching named withType",
                "testing.suites.@('x')\n",
                false,
            ),
            ("shade create", "testing { suites { @('x') { } } }\n", true),
            (
                "useJUnitJupiter useKotlinTest useSpock TestingExtension JvmTestSuitePlugin",
                "def x = y.@\n",
                true,
            ),
            ("useJUnit useTestNG", "testing.suites.test.@()\n", true),
            ("useJUnit useTestNG", "x.@('1')\n", true),
            ("useJUnit useTestNG", "x.@()\n", false),
            ("useJUnit useTestNG", "x.@ { y }\n", false),
            // The extension, given to something.
            ("= (", "x @ testing\n", true),
            (",", "x(y @ testing)\n", true),
            (": +", "x @ testing\n", false),
            (".x :1 =1", "x(y, testing@)\n", false),
        ],
    );
    let scripts = [
        // The brackets of a type, one in another.
        (
            true,
            "run<Map<A, B>> { dependencies { api(\"g:a:1\") } }\n",
            false,
        ),
        (
            true,
            "x.run<Map<A, B>> { dependencies { api(\"g:a:1\") } }\n",
            true,
        ),
        (
            true,
            "val f = a -> { dependencies { api(\"g:a:1\") } }\n",
            false,
        ),
        (true, "a < b > { dependencies { api(\"g:a:1\") } }\n", true),
        (true, "configurations.named<A<B>>(\"x\").more(y)\n", true),
        (true, "configurations.named<A>(\"x\").more(y)\n", true),
        (true, "testing { suites { register<A>(\"x\") } }\n", true),
        // A function of that name is defined, not called.
        (true, "fun fromDependencyCollector(x: Any) { }\n", false),
        (true, "x.fromDependencyCollector(y)\n", true),
        // An `import` ends at a `;`.
        (true, "import a.b; x.fromDependencyCollector(y)\n", true),
        (true, "import a.fromDependencyCollector\n", false),
        // A value of the script in the block of a configuration.
        (
            false,
            "def left = x\nconfigurations.api { left.shade(y) }\n",
            false,
        ),
        (false, "configurations.api { left.shade(y) }\n", true),
        // The brackets around a chain, and what is between its links.
        (false, "configurations.own.dependencies.each { }\n", false),
        (false, "configurations*.shade(y)\n", true),
        (false, "configurations.all { }*.shade(y)\n", true),
        (false, "configurations.all { }!!.shade(y)\n", true),
        (false, "configurations!!.own.shade(y)\n", true),
        (false, "configurations?.own?.collect { more(it) }\n", false),
        (false, "configurations.own!!.collect { more(it) }\n", false),
        (false, "configurations.own(x).collect { more(it) }\n", true),
        (
            false,
            "project.configurations.own.collect { more(it) }\n",
            false,
        ),
        (
            false,
            "xs[0].plugins.withId('x') { dependencies { api 'g:a:1' } }\n",
            true,
        ),
        (false, "configurations.api { x[0]; shade(y) }\n", true),
        (
            false,
            "configurations { api { x = [1] } }\nshade(y)\n",
            false,
        ),
        (false, "project!!.dependencies { api 'g:a:1' }\n", false),
        // A task has a closure at most.
        (false, "x.useJUnit(y) { z }\n", true),
        // A method in a suite, called with a closure alone.
        (
            false,
            "testing { suites { test { def d = shade { } } } }\n",
            true,
        ),
        // Branches of a `when` keep the project.
        (
            true,
            "when (x) { 1 -> { dependencies { api(\"g:a:1\") } } }\n",
            false,
        ),
    ];
    check_each(scripts.into_iter().map(|(k, s, w)| (k, s.to_string(), w)));
    // A chain that is longer than what is looked at can end in anything.
    let chain = |n: usize| format!("configurations.api{}\n", ".copy()".repeat(n));
    assert!(noted(false, &chain(40)));
    assert!(!noted(false, &chain(10)));
}

/// The lists of what a script does to other projects.
#[test]
fn every_word_on_other_projects_has_its_effect() {
    let run = |script: &str, words: &str, want: &[&str]| {
        for w in words.split_whitespace() {
            let s = script.replace('@', w);
            let (_, notes) = told("", "", &[("other/build.gradle", &s)]);
            assert_eq!(notes, want, "{s}");
        }
    };
    let own = ["other"];
    let svc = ["other", "svc"];
    let all = ["", "other", "svc"];
    run(
        "dependencies.add('api', d)\nx(project(':svc').@)\n",
        "buildDir configurations displayName extensions file fileTree files group isolated layout \
         name path projectDir sourceSets tasks the version",
        &own,
    );
    run(
        "dependencies.add('api', d)\nx(project(':svc').@)\n",
        "shade",
        &svc,
    );
    run(
        "rootProject.subprojects.@ { dependencies.add('api', x) }\n",
        "each eachWithIndex forEach forEachIndexed onEach withId withPlugin",
        &own,
    );
    run(
        "rootProject.subprojects.@ { dependencies.add('api', x) }\n",
        "all shade",
        &all,
    );
    run(
        "dependencies.add('api', d)\nx(@)\n",
        "project(':svc') project(':svc',y) rootProject",
        &own,
    );
    run(
        "project(@).dependencies.add('api', d)\n",
        "':svc',{x} ':svc',{x},y",
        &svc,
    );
    // The value of a property, set by the script of another project.
    let set = |s: &str| told("ext.sv = '2.12'\n", VERSION, &[("other/build.gradle", s)]).0[0].2;
    for (words, script, want) in [
        (
            "ext extra project this delegate buildscript",
            "@.ext.sv = '2.13'\n",
            true,
        ),
        ("p svc", "@.ext.sv = '2.13'\n", false),
        ("ext extra", "p.@.sv = '2.13'\n", false),
        ("thing", "p.@.sv = '2.13'\n", false),
        (
            "allprojects configure(x) project(':svc') subprojects rootProject.with parent.with \
             findProject(x).with",
            "@ { ext.sv = '2.13' }\n",
            false,
        ),
        ("afterEvaluate", "@ { ext.sv = '2.13' }\n", true),
        ("project(':svc') project?", "@.ext.sv = '2.13'\n", false),
    ] {
        for w in words.split_whitespace() {
            let s = script.replace('@', w);
            // `project?.ext` is the project of the script, and the one that is
            // named has the value that is given there.
            let is_read = s.starts_with("project(':svc')");
            assert_eq!(set(&s), want || w == "project?" || is_read, "{s}");
        }
    }
    // Code that runs whatever happens, and code that need not: in the
    // script that uses the value, which has one from a property too.
    let more = [("gradle.properties", "sv=2.12\n")];
    for (block, want) in [
        ("buildscript { ext.sv = '2.13' }", true),
        ("ext { sv = '2.13' }", true),
        ("xs.each { ext.sv = '2.13' }", false),
        ("if (x) { }\next { sv = '2.13' }", true),
    ] {
        let svc = format!("{block}\n{VERSION}");
        assert_eq!(told("", &svc, &more).0[0].2, want, "{block}");
    }
    let all = "allprojects { ext.sv = '2.13' }";
    assert!(told(all, VERSION, &more).0[0].2, "{all}");
}

/// `(root script, svc script, more files, what svc has)`: the value that
/// Gradle 8.14 gives, and whether it is certain.
type Case = (
    &'static str,
    &'static str,
    &'static [(&'static str, &'static str)],
    Option<&'static str>,
    bool,
);

const ONE: &[(&str, &str)] = &[("gradle.properties", "sv=1\n")];

/// The version of `org.ex:left` in the script `path`.
fn version_in(root: &str, svc: &str, more: &[(&str, &str)], path: &str) -> (Option<String>, bool) {
    let mut files = vec![
        ("settings.gradle", "include 'svc', 'svc:in', 'other'\n"),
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
    let row = out
        .dependencies
        .iter()
        .find(|d| d.provenance.path == path && d.coordinate.name == "org.ex:left");
    let row = row.unwrap_or_else(|| panic!("no row in {path}: {files:?}"));
    let c = row.constraint.as_ref().expect("a version");
    (Some(c.raw.clone()), c.parsed)
}

fn run_cases(cases: &[Case]) {
    for (root, svc, more, want, certain) in cases {
        let (path, user) = match more.iter().find(|f| f.1.contains("org.ex:left")) {
            Some(f) => (f.0, *svc),
            None => ("svc/build.gradle", *svc),
        };
        let (v, sure) = version_in(root, user, more, path);
        let of = format!("{root}---\n{svc}---\n{more:?}\n{v:?}");
        assert_eq!(sure, *certain, "{of}");
        if let Some(want) = want {
            assert_eq!(v.as_deref(), Some(*want), "{of}");
        }
    }
}

/// The order that Gradle documents: the script, the project's own
/// properties, those of the property files, then the parents'.
#[test]
fn a_value_comes_from_the_nearest_place() {
    const V: &str = "dependencies { api \"org.ex:left:$sv\" }\n";
    run_cases(&[
        // A property of the root's file is one of every project.
        ("ext.sv='3'\n", V, ONE, Some("1"), true),
        ("ext.sv='3'\n", V, &[], Some("3"), true),
        (
            "ext.sv='3'\n",
            V,
            &[
                ("gradle.properties", "sv=1\n"),
                ("svc/gradle.properties", "sv=2\n"),
            ],
            Some("2"),
            true,
        ),
        // The parent of a project is not only the root.
        (
            "ext.sv='1'\n",
            "ext.sv='2'\n",
            &[("svc/in/build.gradle", V)],
            Some("2"),
            true,
        ),
        (
            "ext.sv='1'\n",
            "",
            &[("svc/in/build.gradle", V)],
            Some("1"),
            true,
        ),
        // The file of a parent is below that of the root.
        (
            "",
            "",
            &[
                ("gradle.properties", "sv=1\n"),
                ("svc/gradle.properties", "sv=2\n"),
                ("svc/in/build.gradle", V),
            ],
            Some("1"),
            true,
        ),
        // What the root gives all is there before.
        ("subprojects { ext.sv='3' }\n", V, ONE, Some("3"), true),
        ("subprojects { ext { sv='3' } }\n", V, ONE, Some("3"), true),
        (
            "subprojects { if (x) { ext.sv='3' } }\n",
            V,
            ONE,
            None,
            false,
        ),
        (
            "if (x) { subprojects { ext.sv='3' } }\n",
            V,
            ONE,
            None,
            false,
        ),
        (
            "subprojects { ext.sv='3' }\nsubprojects { ext.sv='4' }\n",
            V,
            ONE,
            Some("4"),
            true,
        ),
        // A value is not there before it is given.
        (
            "",
            "dependencies { api \"org.ex:left:$sv\" }\next.sv='2'\n",
            ONE,
            None,
            false,
        ),
        (
            "ext.sv='1'\n",
            "dependencies { api \"org.ex:left:$sv\" }\ndef sv='2'\n",
            &[],
            None,
            false,
        ),
        (
            "",
            "buildscript { dependencies { classpath \"org.ex:left:$sv\" } }\next.sv='2'\n",
            ONE,
            None,
            false,
        ),
        (
            "",
            "ext.sv='2'\ndependencies { api \"org.ex:left:$sv\" }\n",
            ONE,
            Some("2"),
            true,
        ),
        // A name alone gives the property a value too.
        (
            "",
            "sv='2'\ndependencies { api \"org.ex:left:$sv\" }\n",
            ONE,
            Some("2"),
            true,
        ),
        (
            "",
            "if (x) { sv='2' }\ndependencies { api \"org.ex:left:$sv\" }\n",
            ONE,
            Some("2 | 1"),
            false,
        ),
        // A value is made with those of its own place.
        (
            "ext.base='1'\next.sv=\"$base\"\n",
            "ext.base='2'\ndependencies { api \"org.ex:left:$sv\" }\n",
            &[],
            Some("1"),
            true,
        ),
        (
            "def base='1'\next.sv=base\n",
            "def base='2'\ndependencies { api \"org.ex:left:$sv\" }\n",
            &[],
            Some("1"),
            true,
        ),
    ]);
}

/// Whose property a use names.
#[test]
fn a_use_says_whose_value_it_is() {
    let both = |read: &str| {
        let svc = format!("ext.sv='2'\ndependencies {{ api {read} }}\n");
        version_in("ext.sv='1'\n", &svc, &[], "svc/build.gradle")
    };
    for (read, want) in [
        ("\"org.ex:left:${rootProject.sv}\"", "1"),
        ("\"org.ex:left:$rootProject.sv\"", "1"),
        ("\"org.ex:left:${rootProject.ext.sv}\"", "1"),
        ("\"org.ex:left:${rootProject.ext['sv']}\"", "1"),
        ("\"org.ex:left:${rootProject?.ext?.sv}\"", "1"),
        ("\"org.ex:left:${project?.parent?.sv}\"", "1"),
        ("\"org.ex:left:${rootProject.property('sv')}\"", "1"),
        (
            "\"org.ex:left:${rootProject.findProperty('sv') ?: '9'}\"",
            "1",
        ),
        ("\"org.ex:left:${parent.sv}\"", "1"),
        ("\"org.ex:left:${project.rootProject.sv}\"", "1"),
        (
            "group: 'org.ex', name: 'left', version: rootProject.sv",
            "1",
        ),
        ("\"org.ex:left:$sv\"", "2"),
        ("\"org.ex:left:$sv.1a\"", "2.1a"),
        ("\"org.ex:left:${project.sv}\"", "2"),
        ("\"org.ex:left:${this.sv}\"", "2"),
        ("\"org.ex:left:${ext.sv}\"", "2"),
        ("\"org.ex:left:${ext.get('sv')}\"", "2"),
        ("\"org.ex:left:${project.properties['sv']}\"", "2"),
        ("\"org.ex:left:${project.properties.sv}\"", "2"),
        ("\"org.ex:left:${project(':svc').sv}\"", "2"),
        ("\"org.ex:left:${project(':').sv}\"", "1"),
        ("\"org.ex:left:${sv.toString()}\"", "2"),
        ("\"org.ex:left:${sv as String}\"", "2"),
    ] {
        assert_eq!(both(read), (Some(want.to_string()), true), "{read}");
    }
    // An expression that is not one name is not evaluated.
    for read in [
        "\"org.ex:left:${property('sv').replace('2', '8')}\"",
        "\"org.ex:left:${sv.trim()}\"",
        "\"org.ex:left:${hasProperty('sv') ? '7' : sv}\"",
        "\"org.ex:left:${property('sv') + property('sv')}\"",
        "\"org.ex:left:${System.getProperty('sv')}\"",
        "\"org.ex:left:${providers.systemProperty('sv').get()}\"",
        "\"org.ex:left:${gradle.ext.sv}\"",
        "\"org.ex:left:${properties.sv}\"",
        "\"org.ex:left:${ext.f('sv')}\"",
    ] {
        assert!(!both(read).1, "{read}");
    }
    // A default counts when the value need not be there.
    let read = "dependencies { api \"org.ex:left:${findProperty('sv') ?: '9'}\" }\n";
    let of = |s: &str| version_in("", &format!("{s}{read}"), &[], "svc/build.gradle").1;
    assert!(of("ext.sv='2'\n"));
    assert!(!of("if (x) { ext.sv='2' }\n"));
    // Only the files say what a property of Gradle is, and only the root's.
    let read = "dependencies { api \"org.ex:left:${providers.gradleProperty('sv').get()}\" }\n";
    let more = [ONE[0], ("svc/gradle.properties", "sv=2\n")];
    let of = version_in(
        "ext.sv='3'\n",
        &format!("ext.sv='4'\n{read}"),
        &more,
        "svc/build.gradle",
    );
    assert_eq!(of, (Some("1".to_string()), true));
    // A variable of the script is not a property.
    let svc = "def sv='2'\ndependencies { api \"org.ex:left:${project.sv}\" }\n";
    let of = version_in("ext.sv='1'\n", svc, &[], "svc/build.gradle");
    assert_eq!(of, (Some("1".to_string()), true));
    // What every project has of its own.
    let names = "version group status description name path parent project rootProject \
                 projectDir rootDir buildDir buildFile childProjects displayName gradle layout \
                 logger providers tasks";
    for (name, certain) in names.split_whitespace().map(|n| (n, false)) {
        let svc = format!("dependencies {{ api \"org.ex:left:${name}\" }}\n");
        let root = format!("ext.{name}='1'\n");
        assert_eq!(
            version_in(&root, &svc, &[], "svc/build.gradle").1,
            certain,
            "{name}"
        );
    }
    let file = [("gradle.properties", "version=1\n")];
    let svc = "dependencies { api \"org.ex:left:$version\" }\n";
    assert_eq!(
        version_in("", svc, &file, "svc/build.gradle"),
        (Some("1".into()), true)
    );
    let svc = format!("version='2'\n{svc}");
    assert_eq!(
        version_in("", &svc, &file, "svc/build.gradle"),
        (Some("2".into()), true)
    );
}

/// `sv` is 1 in a script and can be 2 by the line `@`.
#[test]
fn a_name_that_is_not_said_makes_every_name_uncertain() {
    const V: &str = "dependencies { api \"org.ex:left:$sv\" }\n";
    let own = |s: &str| {
        let svc = format!("ext.sv='1'\n{s}\n{V}");
        version_in("", &svc, &[], "svc/build.gradle").1
    };
    for s in [
        "ext[k]='2'",
        "ext[k] += '2'",
        "ext.\"$k\"='2'",
        "ext[\"s$k\"]='2'",
        "ext.set(k, '2')",
        "ext.setProperty(k, '2')",
        "ext?.set(k, '2')",
        "project?.ext?.set(k, '2')",
        "ext?.sv='2'",
        "ext.putAll([sv:'2'])",
        "ext { set(k, '2') }",
        "setProperty(k, '2')",
        "setProperty \"s$k\", '2'",
        "project.setProperty(k, '2')",
        "project[k]='2'",
        "this[k]='2'",
        "project.\"$k\"='2'",
        "[sv:'2'].each { a, b -> ext[a]=b }",
        "[sv:'2'].each { a, b -> project.ext.set(a, b) }",
        "extensions.extraProperties.set(k, '2')",
        "extensions.extraProperties[k]='2'",
        "extensions.getByType(ExtraPropertiesExtension).set(k, '2')",
        "extensions.add(k, '2')",
        "f(ext)",
        "def e = ext",
        "def e = project.ext\ne.sv='2'",
        "def e = extensions.getByType(ExtraPropertiesExtension)",
        "project.getExt()",
        "binding.setVariable(k, '2')",
        "apply from: k",
        "apply from: 'https://h.invalid/a.gradle'",
        "apply from: 'none.gradle'",
        // Those that say the name.
        "extensions.extraProperties.set('sv', '2')",
        "extensions.extraProperties['sv']='2'",
        "extensions.getByType(ExtraPropertiesExtension).sv='2'",
        "extensions.add('sv', '2')",
        "project.getExt().sv='2'",
        "it.sv='2'",
        "ext.sv += '2'",
    ] {
        assert!(!own(s), "{s}");
    }
    // These give it one value that is read.
    for s in [
        "ext.with { sv='2' }",
        "configure(ext) { sv='2' }",
        "sv='2'",
        "project.sv='2'",
        "this.sv='2'",
    ] {
        assert!(own(s), "{s}");
    }
    for s in [
        "ext['b']='2'",
        "ext.\"b\"='2'",
        "ext.set('b', '2')",
        "ext { set('b', '2') }",
        "setProperty('b', '2')",
        "project['b']='2'",
        "extensions.extraProperties.set('b', '2')",
        "extensions.getByType(ExtraPropertiesExtension).set('b', '2')",
        "extensions.add('b', x)",
        "extensions.add(Left, 'b', x)",
        "System.setProperty(k, '2')",
        "props.setProperty(k, '2')",
        "def y = ext[k]",
        "def y = ext.b",
        "def y = ext?.b",
        "set(k, '2')",
        "ext { b = f(x) }",
        "if (ext[k] == '2') { }",
        "if (ext.has(k)) { }",
        "artifact { ext = 'jar' }",
        "f(ext: 'jar')",
        "with(ext) { b='2' }",
        "def y = libs.a.ext.b",
        "def ext = x\nf(ext)",
        "x.set(k, '2')",
    ] {
        assert!(own(s), "{s}");
    }
    // By the script of a parent, of another project, of the settings, and of
    // the build logic.
    let from = |path: &str, s: &str| {
        let text = format!("{s}\n");
        let more = [("svc/build.gradle", V), (path, text.as_str())];
        version_in("ext.sv='1'\n", "", &more, "svc/build.gradle").1
    };
    let logic = "buildSrc/src/main/groovy/P.groovy";
    for (path, s) in [
        ("build.gradle", "ext.sv='1'\next[k]='2'"),
        ("build.gradle", "ext.sv='1'\nsubprojects { ext[k]='2' }"),
        ("build.gradle", "ext.sv='1'\nsubprojects { apply from: k }"),
        ("other/build.gradle", "rootProject.ext[k]='2'"),
        ("other/build.gradle", "project(':svc').ext[k]='2'"),
        ("other/build.gradle", "p.ext[k]='2'"),
        ("other/build.gradle", "def r = rootProject\nr.sv='2'"),
        (
            "settings.gradle",
            "include 'svc'\ngradle.beforeProject { it.ext.sv='2' }",
        ),
        (
            "settings.gradle",
            "include 'svc'\ngradle.beforeProject { ext { sv='2' } }",
        ),
        (
            "settings.gradle",
            "include 'svc'\ngradle.beforeProject { it.ext[k]='2' }",
        ),
        (
            "settings.gradle",
            "include 'svc'\ngradle.startParameter.projectProperties = [sv:'2']",
        ),
        (
            "settings.gradle",
            "include 'svc'\ngradle.startParameter.projectProperties.put('sv', '2')",
        ),
        (logic, "class P { void apply(Project p) { p.ext.sv='2' } }"),
        (
            logic,
            "class P { void apply(Project p) { p.ext { sv='2' } } }",
        ),
        (logic, "class P { void apply(Project p) { p.ext[k]='2' } }"),
        (
            logic,
            "class P { void apply(Project p) { p.setProperty(k, '2') } }",
        ),
        (
            logic,
            "class P { void apply(Project p) { p.extensions.extraProperties.set('sv', '2') } }",
        ),
    ] {
        assert!(!from(path, s), "{path}: {s}");
    }
    for (path, s) in [
        ("other/build.gradle", "ext[k]='2'"),
        ("other/build.gradle", "ext.sv='2'"),
        ("settings.gradle", "include 'svc'\next.sv='2'"),
        (
            "settings.gradle",
            "include 'svc'\nif (gradle.startParameter.projectProperties.get('x')) { }",
        ),
        (
            "settings.gradle",
            "include 'svc'\ngradle.beforeProject { it.ext.b='2' }",
        ),
        (
            logic,
            "class P { void apply(Project p) { sv='2'; b[k]='2'; props.setProperty(k, '2') } }",
        ),
        (
            logic,
            "import org.gradle.api.plugins.ExtraPropertiesExtension\nclass P { }",
        ),
        (
            logic,
            "class P { void apply(DockerExtension ext) { f(ext) } }",
        ),
        (
            logic,
            "class P { void f(p) { ExtraPropertiesExtension ext = p.getExtensions().getExtraProperties(); ext.set('b', '2') } }",
        ),
    ] {
        assert!(from(path, s), "{path}: {s}");
    }
}

/// A map is what its script says as long as nothing else gets it.
#[test]
fn a_map_that_is_handed_on_can_change() {
    let run = |root: &str, svc: &str| {
        let svc = format!("{svc}\ndependencies {{ api \"org.ex:left:${{v.a}}\" }}\n");
        version_in(root, &svc, &[], "svc/build.gradle")
    };
    let map = "ext.v = [a:'1']\n";
    assert_eq!(run(map, ""), (Some("1".into()), true));
    for s in [
        "v.putAll([a:'2'])",
        "v.put(k, '2')",
        "v[k]='2'",
        "v << [a:'2']",
        "f(v)",
        "f v",
        "def w = v\nw.a='2'",
        "rootProject.ext.v.putAll([a:'2'])",
        "v.with { a='2' }",
        "v?.remove('a')",
        "return v",
    ] {
        // Nothing runs behind a `return`.
        assert!(s == "return v" || !run(map, s).1, "svc: {s}");
        assert!(!run(&format!("{map}{s}\n"), "").1, "root: {s}");
    }
    // This one is read.
    let two = "rootProject.v.a='2'";
    assert_eq!(run(map, two), (Some("2".into()), true));
    let of = run(&format!("{map}{two}\n"), "");
    assert_eq!(of, (Some("2".into()), true));
    for s in [
        "v.any { x }",
        "v.collect { x }",
        "v.collectEntries { x }",
        "v.containsKey('b')",
        "v.containsValue('b')",
        "v.each { k, x -> y }",
        "v.entrySet()",
        "v.every { x }",
        "v.find { x }",
        "v.findAll { x }",
        "v.forEach { k, x -> y }",
        "v.get('b')",
        "v.isEmpty()",
        "v.keySet()",
        "v.size()",
        "v.toString()",
        "v.values()",
        "def w = v.b",
        "def w = v['b']",
        "for (e in v) { }",
        "if (v.containsKey('b')) { }",
        "f(v: 1)",
        "x.v.putAll([a:'2'])",
        "println \"${v.a}\"",
    ] {
        assert!(run(map, s).1, "svc: {s}");
        assert!(run(&format!("{map}{s}\n"), "").1, "root: {s}");
    }
    // By a script that does not have it.
    let read = "dependencies { api \"org.ex:left:${v.a}\" }\n";
    for (s, certain) in [
        ("v.a='2'\n", false),
        ("v.b='2'\n", false),
        ("w.a='2'\n", true),
    ] {
        let of = version_in(map, read, &[("other/build.gradle", s)], "svc/build.gradle");
        assert_eq!(of.1, certain, "{s}");
    }
    // By two scripts that one applies.
    for (b, has, certain) in [
        ("ext.v = [a:'1']\n", "1", true),
        ("ext.v = [a:'2']\n", "2 | 1", false),
    ] {
        let more = [
            (
                "z.gradle",
                "apply from: 'x.gradle'\napply from: 'y.gradle'\n",
            ),
            ("x.gradle", map),
            ("y.gradle", b),
        ];
        let of = version_in("apply from: 'z.gradle'\n", read, &more, "svc/build.gradle");
        assert_eq!(of, (Some(has.into()), certain), "{b}");
    }
    // Through another name for it.
    let of = run(map, "ext.v = rootProject.v");
    assert_eq!(of, (Some("1".into()), true));
    let index = "dependencies { api \"org.ex:left:${v['a']}\" }\n";
    let of = version_in(map, index, &[], "svc/build.gradle");
    assert_eq!(of, (Some("1".into()), true));
}

/// A script that is applied by a path sets the properties of its project.
#[test]
fn a_script_that_is_applied_gives_values() {
    const V: &str = "dependencies { api \"org.ex:left:$sv\" }\n";
    let run = |apply: &str, z: &str| {
        let root = format!("ext.sv='1'\n{apply}\n");
        let more = [("z.gradle", z), ("y.gradle", "ext.sv='2'\n")];
        version_in(&root, V, &more, "svc/build.gradle").1
    };
    for apply in [
        "apply from: 'z.gradle'",
        "apply from: \"$rootDir/z.gradle\"",
        "apply from: rootProject.file('z.gradle')",
        "apply(from: \"${rootProject.projectDir}/z.gradle\")",
        "if (x) { apply from: 'z.gradle' }",
        "subprojects { apply from: \"$rootDir/z.gradle\" }",
        "project(':svc').apply from: 'z.gradle'",
        "def p = project(':svc')\np.apply from: 'z.gradle'",
    ] {
        // The block for others is read with what it applies.
        let is_read = apply.starts_with("subprojects");
        assert_eq!(run(apply, "ext.sv='2'\n"), is_read, "{apply}");
        assert!(!run(apply, "ext[k]='2'\n"), "{apply}");
        assert!(run(apply, "ext.sv='1'\n"), "{apply}");
        assert!(run(apply, "ext.b='2'\n"), "{apply}");
        // A variable of that script is its own.
        assert!(run(apply, "def sv='2'\n"), "{apply}");
        // One that it applies itself, and one that applies itself.
        assert!(!run(apply, "apply from: 'y.gradle'\n"), "{apply}");
        assert!(!run(apply, "apply from: 'z.gradle'\n"), "{apply}");
    }
    // It alone has the value.
    let more = [("z.gradle", "ext.sv='2'\n")];
    let of = version_in(
        "apply from: \"$rootDir/z.gradle\"\n",
        V,
        &more,
        "svc/build.gradle",
    );
    assert_eq!(of, (Some("2".into()), true));
    // And a file has another: only one of them is there before.
    let more = [more[0], ONE[0]];
    let svc = format!("apply from: \"$rootDir/z.gradle\"\n{V}");
    assert!(!version_in("", &svc, &more, "svc/build.gradle").1);
    let maybe = format!("if (x) {{ apply from: \"$rootDir/z.gradle\" }}\n{V}");
    assert!(!version_in("ext.sv='1'\n", &maybe, &more[..1], "svc/build.gradle").1);
}

/// What `evaluationDependsOn` turns around.
#[test]
fn a_project_that_is_evaluated_first_sees_less() {
    let more = [(
        "svc/in/build.gradle",
        "dependencies { api \"org.ex:left:$sv\" }\n",
    )];
    for (s, certain) in [
        ("ext.sv='2'\n", true),
        ("evaluationDependsOn(':svc:in')\next.sv='2'\n", false),
        ("evaluationDependsOnChildren()\next.sv='2'\n", false),
    ] {
        let of = version_in("ext.sv='1'\n", s, &more, "svc/in/build.gradle");
        assert_eq!(of.1, certain, "{s}");
    }
}

/// The delegates of Kotlin, and its names.
#[test]
fn a_kotlin_value_is_that_of_its_delegate() {
    let run = |svc: &str| {
        let files = [
            ("settings.gradle.kts", "include(\"svc\")\n"),
            ("build.gradle.kts", "extra[\"sv\"] = \"3\"\n"),
            ("gradle.properties", "sv=1\nother=5\n"),
            ("buildSrc/src/main/kotlin/V.kt", "const val named = \"7\"\n"),
            ("svc/build.gradle.kts", svc),
        ]
        .map(|(p, t)| (p.to_string(), t.to_string()));
        let out = parse_all(&files, &[]);
        let row = out
            .dependencies
            .iter()
            .find(|d| d.coordinate.name == "org.ex:left");
        let c = row.unwrap().constraint.clone().unwrap();
        c.parsed.then_some(c.raw)
    };
    let dep = |v: &str| format!("dependencies {{ api(\"org.ex:left:{v}\") }}\n");
    for (s, v, want) in [
        ("", "${project.property(\"sv\")}", Some("1")),
        ("", "${rootProject.extra[\"sv\"]}", Some("3")),
        ("", "${rootProject.extra.get(\"sv\") as String}", Some("3")),
        ("extra[\"sv\"] = \"2\"\n", "${extra[\"sv\"]}", Some("2")),
        ("extra[\"sv\"] = \"2\"\n", "${property(\"sv\")}", Some("2")),
        (
            "extra.set(\"sv\", \"2\")\n",
            "${project.extra[\"sv\"]!!}",
            Some("2"),
        ),
        ("val sv by extra(\"2\")\n", "$sv", Some("2")),
        ("val sv: String by extra(\"2\")\n", "$sv", Some("2")),
        ("val sv by extra { \"2\" }\n", "$sv", Some("2")),
        ("val sv by extra { f() }\n", "$sv", None),
        ("val sv by extra(f())\n", "$sv", None),
        ("val f = \"2\"\nval sv by extra(f)\n", "$sv", Some("2")),
        (
            "val sv by extra { \"2\" }\nextra[\"sv\"] = \"2\"\n",
            "$sv",
            Some("2"),
        ),
        ("", "${parent!!.extra[\"sv\"]}", Some("3")),
        ("val sv: String by project\n", "$sv", Some("1")),
        ("val sv: String? by project\n", "$sv", Some("1")),
        ("val sv: String by rootProject.extra\n", "$sv", Some("3")),
        ("val sv: String by rootProject\n", "$sv", Some("3")),
        ("val sv: String by extra\n", "$sv", Some("1")),
        ("val sv by lazy { \"2\" }\n", "$sv", None),
        // Read as the property of that name, whatever `f` is.
        ("val sv: String by f\n", "$sv", Some("1")),
        ("val sv: String = \"2\"\n", "$sv", Some("2")),
        (
            "val sv: CharSequence = \"2\"\nval b: List<String> = x\n",
            "$sv",
            Some("2"),
        ),
        (
            "val sv: kotlin.String = \"1\"\nrun { val sv: kotlin.String = \"2\" }\n",
            "$sv",
            Some("1"),
        ),
        ("extra[k] = \"2\"\n", "${property(\"sv\")}", None),
        (
            "extra.apply { set(\"sv\", \"2\") }\n",
            "${property(\"sv\")}",
            Some("2"),
        ),
        (
            "extra.apply { set(k, \"2\") }\n",
            "${property(\"sv\")}",
            None,
        ),
        (
            "with(extra) { set(\"sv\", \"2\") }\n",
            "${property(\"sv\")}",
            Some("2"),
        ),
        (
            "mapOf(\"sv\" to \"2\").forEach { (a, b) -> extra[a] = b }\n",
            "${extra[\"sv\"]}",
            None,
        ),
        (
            "val e = extra\ne[\"sv\"] = \"2\"\n",
            "${extra[\"sv\"]}",
            None,
        ),
        (
            "val sv = \"2\"\nsetProperty(\"sv\", \"4\")\n",
            "${property(\"sv\")}",
            Some("4"),
        ),
        (
            "val sv = \"2\"\nsetProperty(\"sv\", \"4\")\n",
            "$sv",
            Some("4"),
        ),
        // A property needs its call: a name alone is something else.
        ("", "$other", None),
        ("", "$named", Some("7")),
        ("", "$sv", None),
    ] {
        let s = format!("{s}{}", dep(v));
        assert_eq!(run(&s).as_deref(), want, "{s}");
    }
}

/// A block that says more of the version.
#[test]
fn a_rich_version_is_read_or_said_not_to_be() {
    let run = |s: &str| {
        version_in(
            "",
            &format!("dependencies {{ {s} }}\n"),
            &[],
            "svc/build.gradle",
        )
    };
    for (s, want) in [
        (
            "api('org.ex:left:1') { version { strictly '3' } }",
            Some("strictly=3"),
        ),
        (
            "api('org.ex:left:1') { version { require('3') } }",
            Some("3"),
        ),
        (
            "api('org.ex:left') { version { strictly '3' } }",
            Some("strictly=3"),
        ),
        (
            "api 'org.ex:left:1', { version { strictly '3' } }",
            Some("strictly=3"),
        ),
        ("api('org.ex:left:1') { exclude group: 'x' }", Some("1")),
        ("api('org.ex:left:1') { version { strictly sv } }", None),
        (
            "api('org.ex:left:1') { version { strictly \"$sv\" } }",
            None,
        ),
        (
            "api('org.ex:left:1') { version { prefer '3' } }",
            Some("require=1;prefer=3"),
        ),
        (
            "api('org.ex:left:1') { version { strictly '[1, 4['; prefer '3' } }",
            Some("strictly=[1, 4[;prefer=3"),
        ),
        ("api('org.ex:left:1') { version(f) }", Some("1")),
    ] {
        let (v, certain) = run(s);
        assert_eq!(certain.then_some(v).flatten().as_deref(), want, "{s}");
    }
    for n in [100, 400] {
        let long = format!("api('org.ex:left:1') {{ {} }}", "a; ".repeat(n));
        assert!(run(&long).1, "{n}");
    }
}

/// A project or a configuration that a script keeps can get anything.
#[test]
fn a_project_that_is_kept_is_noted() {
    let adds = "c.dependencies.add(d)\n";
    let reached = |s: &str| {
        let s = format!("{s}\n{adds}");
        svc_noted("", "", &[("other/build.gradle", s.as_str())])
    };
    for s in [
        "def c = project(':svc').configurations.api",
        "def c\nc = project(':svc').configurations.api",
        "def c = project(':svc').configurations",
        "def c = project(':svc').configurations['api']",
        "def c = project(':svc').configurations.getByName('api')",
        "ext.c = project(':svc').configurations.api",
        "ext { c = project(':svc').configurations.api }",
        "Object c = project(':svc').configurations.api",
        "def c = [project(':svc').configurations.api]",
        "def c = [a, project(':svc').configurations.api]",
        "def c = [a: project(':svc').configurations.api]",
        "def c = x ? project(':svc').configurations.api : y",
        "def c() { project(':svc').configurations.api }",
        "def c() { return project(':svc').configurations.api }",
        "def c = { project(':svc').configurations.api }",
        "def f(c) { y }\nf(project(':svc').configurations.api)",
        "def f(a, c) { y }\nf(x, project(':svc').configurations.api)",
        "def c = project.project(':svc').configurations.api",
        "def c = rootProject.childProjects.svc.configurations.api",
        "def c = rootProject",
        "def c = rootProject.subprojects.findAll { x }",
        "def c = a + rootProject.subprojects",
        "def c = project.rootProject.project(':svc').configurations.api",
    ] {
        assert!(reached(s), "{s}");
    }
    for s in [
        "x(project(':svc').configurations.api)",
        "x(rootProject.project(':svc').configurations.api)",
        "classpath = project(':svc').configurations.api",
        "x.classpath = project(':svc').configurations.api",
        "def c = project(':svc').configurations.api.files",
        "def c = project(':svc').version",
        "def c = rootProject.sv",
        "def c = rootProject.file('a')",
        "def c = rootProject.ext.b",
        "if (rootProject.x == y) { }",
        "xs.each { project(':svc').configurations.api }",
    ] {
        assert!(!reached(s), "{s}");
    }
    // What leads from one project to others.
    for w in "collect filter find findAll matching".split_whitespace() {
        let s = format!("def c = rootProject.subprojects.{w} {{ x }}");
        assert!(reached(&s), "{s}");
    }
    for w in "findProject('a') project('a') childProjects.get('a') childProjects.getAt('a') \
              childProjects.values() subprojects.get(0) subprojects.getAt(0) subprojects.first() subprojects.toList() parent rootProject \
              allprojects"
        .split_whitespace()
    {
        let s = format!("def c = rootProject.{w}");
        assert!(reached(&s), "{s}");
    }
    // The same in Kotlin.
    let kotlin = |s: &str| {
        let s = format!("{s}\n{adds}");
        let files = [
            ("settings.gradle.kts", "include(\"svc\", \"other\")\n"),
            ("svc/build.gradle.kts", ""),
            ("other/build.gradle.kts", s.as_str()),
        ]
        .map(|(p, t)| (p.to_string(), t.to_string()));
        notes_of(&files).iter().any(|n| n == "svc/build.gradle.kts")
    };
    let api = "project(\":svc\").configurations[\"api\"]";
    for s in [
        "val c = @",
        "val c: Configuration = @",
        "val c: Provider<Configuration> = @",
        "fun c() = @",
        "fun c(): Configuration = @",
        "val c by lazy { @ }",
        "val c = listOf(@)",
        "val c = mapOf(\"a\" to @)",
        "extra[\"c\"] = @",
    ] {
        assert!(kotlin(&s.replace('@', api)), "{s}");
    }
    for s in ["f(@)", "x.y = @", "val c = @.files"] {
        assert!(!kotlin(&s.replace('@', api)), "{s}");
    }
    // The XML of a POM has dependencies of its own.
    let xml = "def c = rootProject.subprojects.findAll { x }\nconfigurations.api.more(d)\npom.withXml { asNode().dependencies.each { y } }\n";
    assert!(!svc_noted("", "", &[("other/build.gradle", xml)]));
}

/// Who uses one thing of a source file does not use the others.
#[test]
fn a_source_counts_by_what_it_defines() {
    let run = |source: &str, script: &str| with_logic(source, script);
    let adds = "fun Project.more() { dependencies.add(\"api\", \"org.ex:left:1\") }\n";
    let sets = "val Project.sourceSets get() = the<SourceSetContainer>()\n";
    for source in [format!("{sets}{adds}"), format!("{adds}{sets}")] {
        assert!(!run(&source, "sourceSets { }\n"), "{source}");
        assert!(run(&source, "more()\n"), "{source}");
    }
    // One that uses the other, and code outside of all.
    let uses = format!("{adds}fun Project.wrap() {{ more() }}\nfun Project.b() {{ }}\n");
    assert!(run(&uses, "wrap()\n"));
    assert!(!run(&uses, "b()\n"));
    let before = format!("dependencies.add(\"api\", d)\n{sets}");
    assert!(run(&before, "sourceSets { }\n"));
    let applies = format!("fun Project.more() {{ apply(from = \"a.gradle\") }}\n{sets}");
    assert!(run(&applies, "more()\n"));
    assert!(!run(&applies, "sourceSets { }\n"));
    // Brackets without a partner: nothing says what is whose.
    let open = format!("{sets}fun Project.more() {{ dependencies.add(\"api\", d)\n");
    assert!(run(&open, "sourceSets { }\n"));
    // Only a class can be the plugin that nothing registers.
    let own = "plugins { id(\"left.own\") }\n";
    assert!(!run(&format!("{sets}{adds}"), own));
    let class = "class P : Plugin<Project> { override fun apply(p: Project) { p.dependencies.add(\"api\", d) } }\n";
    assert!(run(class, own));
    // A class inside another.
    let inner = "object A { object B { fun f(p: Project) { p.dependencies.add(\"api\", d) } } }\nobject C { }\n";
    assert!(run(inner, "B.f(project)\n"));
    assert!(!run(inner, "C.f(project)\n"));
}

/// The work of names over applied scripts grows with the build.
#[test]
fn the_work_of_applied_scripts_grows_with_the_build() {
    use crate::work::steps_of;
    let build = |n: usize, kind: &str| -> Vec<(String, String)> {
        let all: String = (0..n)
            .map(|i| format!("apply from: \"$rootDir/z{i}.gradle\"\n"))
            .collect();
        let settings = (0..n).map(|i| format!("include 'p{i}'\n")).collect();
        let mut files = vec![("settings.gradle".to_string(), settings)];
        let (root, each) = match kind {
            "root" => (all, String::new()),
            "each" => (
                String::new(),
                "apply from: \"$rootDir/all.gradle\"\n".into(),
            ),
            _ => ("apply from: 'z0.gradle'\n".into(), String::new()),
        };
        if kind == "each" {
            let all: String = (0..n)
                .map(|i| format!("apply from: 'z{i}.gradle'\n"))
                .collect();
            files.push(("all.gradle".into(), all));
        }
        files.push(("build.gradle".into(), root));
        for i in 0..n {
            let next = match kind {
                "chain" if i + 1 < n => format!("apply from: 'z{}.gradle'\n", i + 1),
                _ => String::new(),
            };
            files.push((format!("z{i}.gradle"), format!("{next}ext.v{i}='{i}'\n")));
            let dep = format!("{each}dependencies {{ api \"org.ex:left:$v{i}\" }}\n");
            files.push((format!("p{i}/build.gradle"), dep));
        }
        files
    };
    for kind in ["root", "each", "chain"] {
        let steps = |n: usize| {
            let files = build(n, kind);
            let mut certain = 0;
            let of = steps_of(|| {
                let out = parse_all(&files, &[]);
                let sure = out
                    .dependencies
                    .iter()
                    .filter(|d| d.constraint.as_ref().is_some_and(|c| c.parsed));
                certain = sure.count();
            });
            (of, certain)
        };
        let ((one, a), (two, b)) = (steps(300), steps(600));
        if kind != "chain" {
            assert!(two < one * 5 / 2, "{kind}: {one} {two}");
            assert_eq!((a, b), (300, 600), "{kind}");
        }
        // Over the cap a value is there and not certain.
        if kind == "chain" {
            assert_eq!(a, 300);
            let (many, c) = steps(900);
            assert!(c < 900, "{c}");
            assert!(many < 40 * super::gradle::MAX_GIVEN as u64, "{many}");
        }
    }
}

/// The innermost block says for which projects a declaration is.
#[test]
fn a_block_in_a_block_is_for_the_inner_projects() {
    let rows = |root: &str| {
        let files = [
            ("settings.gradle", "include 'svc'\n"),
            ("build.gradle", root),
            ("svc/build.gradle", ""),
        ]
        .map(|(p, t)| (p.to_string(), t.to_string()));
        let out = parse_all(&files, &[]);
        let of = |d: &crate::model::Dependency| out.modules[d.module.0 as usize].path.clone();
        out.dependencies.iter().map(of).collect::<Vec<_>>()
    };
    let dep = "dependencies { api 'org.ex:left:1' }";
    let two = format!("allprojects {{ subprojects {{ {dep} }} }}\n");
    assert_eq!(rows(&two), ["svc"]);
    assert_eq!(rows(&format!("allprojects {{ {dep} }}\n")), ["", "svc"]);
}

/// The group of a project is in its own property file, that of the root, or
/// one between.
#[test]
fn a_group_comes_from_the_property_files() {
    let run = |files: &[(&str, &str)]| {
        let mut all = vec![
            ("settings.gradle", "include 'svc', 'svc:in'\n"),
            ("svc/in/build.gradle", "plugins { id 'maven-publish' }\n"),
        ];
        all.extend(files);
        let all: Vec<_> = all
            .iter()
            .map(|(p, t)| (p.to_string(), t.to_string()))
            .collect();
        let out = parse_all(&all, &[]);
        out.publications.first().map(|p| p.coordinate.name.clone())
    };
    let root = ("gradle.properties", "GROUP=org.root\n");
    let between = ("svc/gradle.properties", "GROUP=org.svc\n");
    let own = ("svc/in/gradle.properties", "GROUP=org.in\n");
    assert_eq!(run(&[]), None);
    assert_eq!(run(&[between]).as_deref(), Some("org.svc:in"));
    assert_eq!(run(&[between, root]).as_deref(), Some("org.root:in"));
    assert_eq!(run(&[between, root, own]).as_deref(), Some("org.in:in"));
}

/// `mavenBom` and `protoc` are for the project, and the last word of an alias
/// is a part of it.
#[test]
fn rows_of_other_blocks_have_their_scope() {
    use crate::model::Scope;
    let files = [
        (
            "build.gradle",
            "dependencyManagement { imports { mavenBom 'org.ex:bom:1' } }\nprotobuf { protoc { artifact = 'org.ex:protoc:1' } }\ndependencies { api libs.plugins.left.core\n api libs.plugins.left.core.markerCoordinates }\n",
        ),
        (
            "gradle/libs.versions.toml",
            "[plugins]\nleft-core = { id = \"org.left\", version = \"1\" }\n",
        ),
    ]
    .map(|(p, t)| (p.to_string(), t.to_string()));
    let out = parse_all(&files, &[]);
    let of = |name: &str| -> Vec<Scope> {
        let rows = out
            .dependencies
            .iter()
            .filter(|d| d.coordinate.name == name);
        rows.map(|d| d.scope).collect()
    };
    assert_eq!(of("org.ex:bom"), [Scope::Import]);
    assert!(!of("org.ex:protoc").contains(&Scope::Test));
    assert_eq!(of("org.left:org.left.gradle.plugin").len(), 2);
}

/// A script that the root applies publishes the projects as the root does.
#[test]
fn a_script_that_the_root_applies_can_publish() {
    let run = |root: &str| {
        let files = [
            ("settings.gradle", "include 'svc', 'other'\n"),
            ("gradle.properties", "GROUP=org.ex\n"),
            ("build.gradle", root),
            ("pub.gradle", "subprojects { publishing { } }\n"),
            ("svc/build.gradle", ""),
            ("other/build.gradle", "plugins { id 'maven-publish' }\n"),
        ]
        .map(|(p, t)| (p.to_string(), t.to_string()));
        let out = parse_all(&files, &[]);
        let names = out.publications.iter().map(|p| p.coordinate.name.clone());
        names.collect::<Vec<_>>()
    };
    assert_eq!(run(""), ["org.ex:other"]);
    let both = run("apply from: \"$rootDir/pub.gradle\"\n");
    assert!(both.contains(&"org.ex:svc".to_string()), "{both:?}");
}

/// Each token of a script is looked at a bounded number of times, however the
/// blocks, names and variables are written.
#[test]
fn the_work_of_a_script_grows_with_its_size() {
    use crate::work::steps_of;
    const USES: &str = "dependencies { api \"org.ex:left:$sv\" }\n";
    type Script = fn(usize) -> String;
    let scripts: [(&str, Script); 7] = [
        ("closures", |n| "x { a, b -> sv = '2' }\n".repeat(n)),
        ("parameters", |n| "xs.each { sv -> y }\n".repeat(n)),
        ("variables", |n| "def sv = '1'\n".repeat(n)),
        ("applies", |n| "apply from: 'x', to: y\n".repeat(n)),
        ("nested", |n| "apply { x ".repeat(n) + &"}".repeat(n)),
        ("links", |n| "project.".repeat(n) + "ext.sv = '1'\n"),
        ("uses", |n| USES.repeat(n)),
    ];
    for (name, script) in scripts {
        let steps = |n: usize| {
            let files = [
                ("settings.gradle".to_string(), "include 'svc'\n".to_string()),
                ("build.gradle".to_string(), script(n)),
                ("svc/build.gradle".to_string(), script(n) + USES),
            ];
            steps_of(|| {
                parse_all(&files, &[]);
            })
        };
        let (one, two) = (steps(400), steps(800));
        assert!(two < one * 5 / 2, "{name}: {one} {two}");
    }
}
