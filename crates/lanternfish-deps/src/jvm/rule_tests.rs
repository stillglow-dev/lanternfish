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

/// The same for a value that a convention script or the root script gives
/// beside another source.
const UNCERTAIN_BESIDE: &[Build] = &[
    // A variable of the root script is not seen in another.
    (
        "def sv = '2.12'\n",
        "",
        &[("gradle.properties", "sv=2.13\n")],
    ),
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
        "v += [left: '3']\n",
    ] {
        assert!(!of(&format!("{map}{more}"))[0].2, "{more}");
    }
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
        "project(':svc') { dependencies { api 'org.ex:left:1' } }\n",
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
        ("thing", "p.@.sv = '2.13'\n", true),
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
            // `project?.ext` is the project of the script.
            assert_eq!(set(&s), want || w == "project?", "{s}");
        }
    }
    // Code that runs whatever happens, and code that need not.
    for (block, want) in [
        ("allprojects { ext.sv = '2.13' }", true),
        ("buildscript { ext.sv = '2.13' }", true),
        ("ext { sv = '2.13' }", true),
        ("xs.each { ext.sv = '2.13' }", false),
        ("if (x) { }\next { sv = '2.13' }", true),
    ] {
        let more = [("gradle.properties", "sv=2.12\n")];
        assert_eq!(told(block, VERSION, &more).0[0].2, want, "{block}");
    }
}
