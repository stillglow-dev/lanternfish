//! What the rows and the build facts say of the same declaration: a version
//! is certain in both or in none. The value that is wanted is the one that
//! Gradle 8.14 and Maven 3.9 have for the build of the case.

use super::tests::parse_all;
use crate::facts::{FactsInput, ModuleFacts, Role, Slot, resolve_corpus, select_all};
use crate::model::SnapshotId;
use crate::parser::{FileKind, Limits, SourceFile};

mod builds;
mod entries;
mod merged;
mod placed;
mod plugins;
mod worked;
mod written;

pub(super) type Files<'f> = Vec<(&'f str, String)>;

/// The certain version of `name` in the script or POM `path`, by the rows: of
/// its module, or of the one that a block in it is for.
fn row(files: &Files<'_>, path: &str, name: &str) -> Option<String> {
    row_of(files, path, name).0
}

/// The same, and whether the row is of the module of `path`.
fn row_of(files: &Files<'_>, path: &str, name: &str) -> (Option<String>, bool) {
    let owned: Vec<(String, String)> = files
        .iter()
        .map(|(p, t)| ((*p).to_string(), t.clone()))
        .collect();
    let out = parse_all(&owned, &[]);
    let dir = crate::parser::dirname(path);
    let named = || {
        out.dependencies
            .iter()
            .filter(|d| d.coordinate.name == name)
    };
    let own = |d: &&crate::model::Dependency| {
        let m = out.modules.get(d.module.0 as usize);
        m.is_some_and(|m| m.path == dir)
    };
    let mut there = named().filter(|d| d.provenance.path == path);
    let row = named().find(own).or_else(|| there.next());
    let row = row.unwrap_or_else(|| panic!("no row: {files:?}"));
    let c = row.constraint.as_ref().filter(|c| c.parsed);
    (c.map(|c| c.raw.clone()), own(&row))
}

fn facts_of(files: &Files<'_>) -> Vec<ModuleFacts> {
    let snapshot = SnapshotId {
        repo_id: "h/r".into(),
        ref_name: "refs/heads/main".into(),
        commit: "c".repeat(40),
    };
    let files: Vec<SourceFile> = files
        .iter()
        .map(|(p, t)| SourceFile {
            path: (*p).into(),
            blob_oid: "a".repeat(40),
            kind: FileKind::Manifest,
            bytes: t.as_bytes().to_vec(),
        })
        .collect();
    let input = FactsInput::from_files(&snapshot, &files, &Limits::DEFAULT);
    let all = resolve_corpus(&[input], &Limits::DEFAULT);
    all.into_iter().flatten().collect()
}

/// The same by the build facts.
pub(super) fn fact(files: &Files<'_>, path: &str, name: &str) -> Option<String> {
    let all = facts_of(files);
    let m = all.iter().find(|m| m.manifest_path == path);
    let m = m.expect("the module");
    let mut of = m.facts.iter();
    let f = of.find(|f| f.name == name && f.condition.is_none() && f.role == Role::Direct);
    let v = select_all(&m.sources, f?, Slot::Declared)?.value?;
    Some(v.trim_start_matches(">=").to_string())
}

/// Whether the build facts leave the version open for what another script or
/// another build with this project can do to it, which a row does not ask.
fn is_left_open(files: &Files<'_>, path: &str) -> bool {
    let all = facts_of(files);
    let m = all.iter().find(|m| m.manifest_path == path);
    let m = m.expect("the module");
    let by_block = m.reasons.iter().any(|r| r == "cross_project_config");
    let of = m.facts.iter().find(|f| f.name == LEFT);
    // The one of the root for a project without a script.
    let is_named = |(p, text): &(&str, String)| *p == path && text.contains("project(");
    if of.is_none() && files.iter().any(is_named) {
        return true;
    }
    let of = of.and_then(|f| select_all(&m.sources, f, Slot::Declared));
    by_block || of.is_some_and(|v| v.reason.as_deref() == Some("conditional_version"))
}

/// What both say, which must be the same. What the script has for another
/// project is no fact of its own.
fn both(files: &Files<'_>, path: &str) -> Option<String> {
    let ((r, own), f) = (row_of(files, path, LEFT), fact(files, path, LEFT));
    let want = r.clone().filter(|_| own);
    // The fact has the kind of the version beside it.
    let want = want.map(|v| v.trim_start_matches("strictly=").to_string());
    if want.is_some() && f.is_none() && is_left_open(files, path) {
        return r;
    }
    assert_eq!(want, f, "the row and the fact of {files:?}");
    r
}

const LEFT: &str = "org.ex:left";
const USES: &str = "dependencies { api \"org.ex:left:$va\" }\n";

/// A build with the root script `root`, the script `a` of the project `:a`,
/// `more` in the settings script, and `va=1` for every project. `g.gradle`
/// gives another value.
fn gradle(root: &str, a: &str, more: &str) -> Files<'static> {
    vec![
        ("settings.gradle", format!("include 'a', 'b'\n{more}\n")),
        ("build.gradle", format!("{root}\n")),
        ("a/build.gradle", a.to_string()),
        ("b/build.gradle", String::new()),
        ("gradle.properties", "va=1\n".into()),
        ("g.gradle", "ext.va = '2'\n".into()),
    ]
}

const A: &str = "a/build.gradle";

/// Each of these gives `:a` the value 2. The way there is not looked for: a
/// property that is set where the project is not known to be that of the
/// script can be one of any project.
#[test]
fn a_script_that_reaches_another_project_makes_its_values_uncertain() {
    for s in [
        "subprojects.each { it.ext { va = '2' } }",
        "apply from: 'g.gradle', to: subprojects",
        "for (p in subprojects) { p.ext { va = '2' } }",
        "[project(':a')].each { it.ext { va = '2' } }",
        "childProjects.each { k, p -> p.ext { va = '2' } }",
        "subprojects.each { p -> p.with { ext.va = '2' } }",
        "subprojects.each { p -> p.apply { from rootProject.file('g.gradle') } }",
        "def f(p) { p.ext { va = '2' } }\nsubprojects.each { f(it) }",
        "def f = { p -> p.ext { va = '2' } }\nsubprojects.each(f)",
        "def f = { ext.va = '2' }\nsubprojects.each { it.with(f) }",
        "project.childProjects.a.ext.va = '2'",
        "project.subprojects[0].ext.va = '2'",
        "subprojects.each { project -> project.ext.va = '2' }",
        "for (Project project : subprojects) { project.ext { va = '2' } }",
        "subprojects.each { p -> p.ext.with { va = '2' } }",
        "subprojects.each { p -> p.afterEvaluate { ext.va = '2' } }\nsubprojects.each { p -> p.ext { va = '2' } }",
        "subprojects.each { p -> p['va'] = '2' }",
        "subprojects.each { p -> [va: '2'].each { k, v -> p[k] = v } }",
        "subprojects.each { p -> [va: '2'].each { k, v -> p.ext[k] = v } }",
        "subprojects.each { p -> p.setProperty('va', '2') }",
        "subprojects.each { p -> p.invokeMethod('setProperty', ['va', '2'] as Object[]) }",
        "subprojects.each { p -> p.\"${'ext'}\" { va = '2' } }",
        "subprojects.each { p -> p.ext([va: '2'].with { m -> { -> m.each { k, v -> set(k, v) } } }) }",
        "def e = project(':a').ext\ne.va = '2'",
        "subprojects.each { configure(it) { ext.va = '2' } }",
        "apply { from 'g.gradle'; to subprojects }",
        "apply([from: 'g.gradle', to: subprojects])",
        "gradle.beforeProject { p -> p.ext { va = '2' } }",
        "subprojects.each { p -> p.extensions.configure(ExtraPropertiesExtension) { it.set('va', '2') } }",
        "switch (1) { case 1: project(':a').ext { va = '2' } }",
        "def o = [from: 'g.gradle', to: subprojects]\napply(o + [:])",
        "subprojects { p -> p.ext { va = '2' } }",
        "allprojects { if (name == 'a') { ext { va = '2' } } }",
        "(1..1).each { i -> subprojects.each { p -> p.ext { va = '2' } } }",
        "def afterEvaluate(c) { project(':a').with(c) }\nafterEvaluate { ext.va = '2' }",
        "configure(project(':a')) { apply from: rootProject.file('g.gradle') }",
        "def va = '3'\ndef f(p) { p.with { va = '2' } }\nsubprojects.each { f(it) }",
        "Eval.me('p', project(':a'), \"p.ext.va = '2'\")",
        "new GroovyShell(new Binding(p: project(':a'))).evaluate(\"p.ext.va = '2'\")",
        "evaluate(new File(rootDir, 'x.gradle'))",
        "subprojects.each { q -> q.apply { from rootProject.file('g.gradle') } }",
    ] {
        // These are read, and that they are run.
        let is_read = [
            "apply from: 'g.gradle', to: subprojects",
            "project.childProjects.a.ext.va = '2'",
            "subprojects { p -> p.ext { va = '2' } }",
            "configure(project(':a')) { apply from: rootProject.file('g.gradle') }",
        ];
        let want = is_read.contains(&s).then_some("2");
        assert_eq!(both(&gradle(s, USES, ""), A).as_deref(), want, "{s}");
    }
}

/// And these leave `:a` with 1.
#[test]
fn a_property_of_the_script_is_only_its_own() {
    for s in [
        "subprojects.each { println it.name }",
        "subprojects.each { p -> p.ext { vb = '2' } }",
        "subprojects { def va = '2' }",
        "subprojects.each { p -> def va = '2' }",
        "def m = [:]\nm['x'] = '2'\n['y'].each { m[it] = '2' }",
        "tasks.register('t') { ext { vb = '2' } }",
        "project.ext.va = '2'",
        "ext { va = '2' }",
        "this.project.ext.va = '2'",
        "if (true) { ext { va = '2' } }",
        "['x'].each { ext { va = '2' } }",
        "afterEvaluate { ext { va = '2' } }",
        "project.with { ext.va = '2' }",
        "ext.with { va = '2' }",
        "configure(project) { ext.va = '2' }",
        "apply from: 'g.gradle'",
        "apply plugin: 'base'",
        "apply(plugin: 'base')",
        "extensions.extraProperties.va = '2'",
        "plugins.withId('base') { ext.va = '2' }\napply plugin: 'base'",
        "String va = '2'",
        "final va = '2'",
        "buildscript { ext.va = '2' }",
        "println ext.has('va')",
        "ext.vb = { -> 'x' }\next.vb()",
    ] {
        let of = both(&gradle(s, USES, ""), A);
        assert_eq!(of.as_deref(), Some("1"), "{s}");
    }
}

/// Code of the settings that sets something in projects.
#[test]
fn settings_can_give_a_project_a_value() {
    for s in [
        "gradle.beforeProject { ext.va = '2' }",
        "gradle.beforeProject { p -> p.va = '2' }",
        "gradle.allprojects { it.va = '2' }",
        "gradle.startParameter.projectProperties += [va: '2']",
        "def f(p) { p.ext { va = '2' } }\ngradle.beforeProject { f(it) }",
        "gradle.projectsLoaded { it.rootProject.subprojects.each { p -> p.ext { va = '2' } } }",
        "gradle.getStartParameter().setProjectProperties([va: '2'])",
        "apply from: 'h.gradle'",
        "gradle.beforeProject { q -> q.va = '2' }",
    ] {
        let mut files = gradle("", USES, s);
        if s.contains("h.gradle") {
            files.push(("h.gradle", "gradle.beforeProject { ext.va = '2' }\n".into()));
        }
        assert_eq!(both(&files, A), None, "{s}");
    }
}

#[test]
fn a_value_of_the_settings_is_none_of_a_project() {
    for s in [
        "ext.va = '2'",
        "gradle.ext.va = '2'",
        "def va = '2'",
        "println gradle.startParameter.projectProperties.get('x')",
        "rootProject.name = 'r'",
    ] {
        let of = both(&gradle("", USES, s), A);
        assert_eq!(of.as_deref(), Some("1"), "{s}");
    }
}

const CATALOG: &str = "[versions]\nx1 = '1'\n[libraries]\nleft = { module = 'org.ex:left', version.ref = 'x1' }\nother = 'org.ex:other:1'\n[bundles]\nall = ['left']\n";

fn catalog(settings: &str, api: &str) -> Files<'static> {
    let more = format!("dependencyResolutionManagement {{ versionCatalogs {{ {settings} }} }}");
    let a = format!("dependencies {{ api {api} }}\n");
    let mut files = gradle("", &a, &more);
    files.push(("gradle/libs.versions.toml", CATALOG.into()));
    files
}

/// The settings can change an entry of a catalog that a file has.
#[test]
fn a_catalog_that_the_settings_change_is_not_what_its_file_says() {
    for s in [
        "libs { version('x1', '2') }",
        "libs { version 'x1', '2' }",
        "libs { ['x1'].each { version(it, '2') } }",
        "all { version('x1', '2') }",
        "configureEach { version('x1', '2') }",
        "if (true) { libs { version('x1', '2') } }",
        "libs { if (true) { version('x1', '2') } }",
        "libs { def b = it; b.version('x1', '2') }",
    ] {
        for api in ["libs.left", "libs.bundles.all"] {
            assert_eq!(both(&catalog(s, api), A), None, "{s} {api}");
        }
    }
    for s in [
        "libs { version('x2', '2') }",
        "libs { library('other', 'org.ex:other:2') }",
        "create('more') { version('x1', '2') }",
        "create('more') { library('left', 'org.ex:left:2') }",
        "libs { if (System.getProperty('q')) { version('x2', '2') } }",
    ] {
        let of = both(&catalog(s, "libs.left"), A);
        assert_eq!(of.as_deref(), Some("1"), "{s}");
    }
}

/// A `version { ... }` counts when it always runs.
#[test]
fn a_version_block_under_a_condition_is_not_certain() {
    for (s, want) in [
        (
            "api('org.ex:left:9') { if (project.hasProperty('q')) { version { strictly '1' } } }",
            None,
        ),
        (
            "api('org.ex:left:9') { if (project.hasProperty('q')) version { strictly '1' } }",
            None,
        ),
        (
            "api('org.ex:left:9') { if (project.hasProperty('q')) { } else version { strictly '1' } }",
            None,
        ),
        (
            "api('org.ex:left:9') { ['1'].each { v -> version { strictly '1' } } }",
            None,
        ),
        (
            "api('org.ex:left:9') { version { strictly '1' }; version { strictly '2' } }",
            Some("strictly=2"),
        ),
        (
            "api('org.ex:left:9') { version { if (project.hasProperty('q')) { strictly '1' } } }",
            None,
        ),
        (
            "api('org.ex:left:9') { version { strictly '1' } }",
            Some("strictly=1"),
        ),
        (
            "api('org.ex:left:9') { it.version { strictly '1' } }",
            Some("strictly=1"),
        ),
        (
            "api('org.ex:left:9') { d -> d.version { strictly '1' } }",
            Some("strictly=1"),
        ),
        ("api('org.ex:left:9') { transitive = false }", Some("9")),
        (
            "api('org.ex:left:9') { version { require '1' } }",
            Some("1"),
        ),
        (
            "api('org.ex:left:9') { because 'version 1'; exclude group: 'x' }",
            Some("9"),
        ),
        (
            "api('org.ex:left:9') { version { strictly '1'; strictly '2' } }",
            Some("strictly=2"),
        ),
    ] {
        let a = format!("dependencies {{ {s} }}\n");
        assert_eq!(both(&gradle("", &a, ""), A).as_deref(), want, "{s}");
    }
}

/// `$version` is the version of the project.
#[test]
fn the_version_of_a_project_is_known_when_one_place_gives_it() {
    for (props, root, a, want) in [
        (
            "va=1\n",
            "",
            "version = '4'\ndependencies { api \"org.ex:left:$version\" }\n",
            Some("4"),
        ),
        (
            "version=5\n",
            "",
            "version = '4'\ndependencies { api \"org.ex:left:$version\" }\n",
            Some("4"),
        ),
        (
            "va=1\n",
            "",
            "dependencies { api \"org.ex:left:$version\" }\nversion = '4'\n",
            None,
        ),
        (
            "version=5\n",
            "",
            "dependencies { api \"org.ex:left:$version\" }\nversion = '4'\n",
            Some("5"),
        ),
        (
            "va=1\n",
            "",
            "version '4'\ndependencies { api \"org.ex:left:$version\" }\n",
            Some("4"),
        ),
        (
            "version=5\n",
            "",
            "version '4'\ndependencies { api \"org.ex:left:$version\" }\n",
            Some("4"),
        ),
        (
            "va=1\n",
            "",
            "if (project.hasProperty('q')) { version = '4' }\ndependencies { api \"org.ex:left:$version\" }\n",
            None,
        ),
        (
            "version=5\n",
            "",
            "if (project.hasProperty('q')) { version = '4' }\ndependencies { api \"org.ex:left:$version\" }\n",
            None,
        ),
        (
            "va=1\n",
            "",
            "version = '3'\nversion = '4'\ndependencies { api \"org.ex:left:$version\" }\n",
            Some("4"),
        ),
        (
            "version=5\n",
            "",
            "version = '3'\nversion = '4'\ndependencies { api \"org.ex:left:$version\" }\n",
            Some("4"),
        ),
        (
            "va=1\n",
            "",
            "dependencies { api \"org.ex:left:$version\" }\n",
            None,
        ),
        (
            "version=5\n",
            "",
            "dependencies { api \"org.ex:left:$version\" }\n",
            Some("5"),
        ),
        (
            "va=1\n",
            "allprojects { version = '6' }",
            "dependencies { api \"org.ex:left:$version\" }\n",
            Some("6"),
        ),
        (
            "va=1\n",
            "subprojects { version = '6' }",
            "dependencies { api \"org.ex:left:$version\" }\n",
            Some("6"),
        ),
        (
            "va=1\n",
            "version = '6'",
            "dependencies { api \"org.ex:left:$version\" }\n",
            None,
        ),
        (
            "va=1\n",
            "version = '6'",
            "dependencies { api \"org.ex:left:${rootProject.version}\" }\n",
            Some("6"),
        ),
        (
            "va=1\n",
            "subprojects.each { it.version = '6' }",
            "dependencies { api \"org.ex:left:$version\" }\n",
            Some("6"),
        ),
        (
            "va=1\n",
            "allprojects { version = '6' }",
            "version = '4'\ndependencies { api \"org.ex:left:$version\" }\n",
            Some("4"),
        ),
        (
            "va=1\n",
            "subprojects { setVersion('6') }",
            "dependencies { api \"org.ex:left:$version\" }\n",
            Some("6"),
        ),
        (
            "version=5\n",
            "subprojects.each { it.setVersion('6') }",
            "dependencies { api \"org.ex:left:$version\" }\n",
            Some("6"),
        ),
        (
            "version=5\n",
            "",
            "ext.version = '7'\ndependencies { api \"org.ex:left:$version\" }\n",
            None,
        ),
        (
            "version=5\n",
            "",
            "apply from: rootProject.file('v.gradle')\ndependencies { api \"org.ex:left:$version\" }\n",
            Some("4"),
        ),
        (
            "va=1\n",
            "evaluationDependsOn(':a')\nversion = '6'",
            "dependencies { api \"org.ex:left:${rootProject.version}\" }\n",
            None,
        ),
        (
            "va=1\n",
            "project(':b').version = '6'",
            "dependencies { api \"org.ex:left:${project(':b').version}\" }\n",
            Some("6"),
        ),
    ] {
        let mut files = gradle(root, a, "");
        files.retain(|f| f.0 != "gradle.properties");
        files.push(("gradle.properties", props.to_string()));
        files.push(("v.gradle", "version = '4'\n".into()));
        assert_eq!(both(&files, A).as_deref(), want, "{props} {root} {a}");
    }
}

/// A variable is known in its block, and stands before a property there.
#[test]
fn a_variable_holds_in_its_block() {
    for (a, want) in [
        (
            "if (true) { def va = '2' }\ndependencies { api \"org.ex:left:$va\" }\n",
            Some("1"),
        ),
        (
            "if (project.hasProperty('q')) { def va = '2' }\ndependencies { api \"org.ex:left:$va\" }\n",
            Some("1"),
        ),
        (
            "if (true) { def va = '2'\ndependencies { api \"org.ex:left:$va\" }\n}\n",
            Some("2"),
        ),
        (
            "dependencies {\n  def va = '2'\n  api \"org.ex:left:$va\"\n}\n",
            Some("2"),
        ),
        (
            "['x'].each { def va = '2' }\ndependencies { api \"org.ex:left:$va\" }\n",
            Some("1"),
        ),
        (
            "def va = '2'\ndependencies { api \"org.ex:left:$va\" }\n",
            Some("2"),
        ),
        // No type stands before the name here.
        (
            "if (2 > va) { }\ndependencies { api \"org.ex:left:$va\" }\n",
            Some("1"),
        ),
        (
            "if (2 < va) { }\ndependencies { api \"org.ex:left:$va\" }\n",
            Some("1"),
        ),
        (
            "List<String> va = ['2']\ndependencies { api \"org.ex:left:$va\" }\n",
            None,
        ),
        (
            "String[] va = ['2']\ndependencies { api \"org.ex:left:$va\" }\n",
            None,
        ),
        (
            "['2'].each { va -> dependencies { api \"org.ex:left:$va\" } }\n",
            None,
        ),
        // It has a value on one path only.
        (
            "['x'].each {\n  def va\n  if (project.hasProperty('q')) { va = '2' }\n  dependencies { api \"org.ex:left:$va\" }\n}\n",
            None,
        ),
        (
            "if (project.hasProperty('q')) { ext { va = '2' } }\ndependencies { api \"org.ex:left:$va\" }\n",
            None,
        ),
        (
            "if (project.hasProperty('q')) { def va = '2' }\n['x'].each {\n  def va\n  dependencies { api \"org.ex:left:$va\" }\n}\n",
            None,
        ),
    ] {
        assert_eq!(both(&gradle("", a, ""), A).as_deref(), want, "{a}");
    }
    // The root script has it for the code that it gives to others.
    for root in [
        "def (va, z) = ['2', '3']",
        "final va = '2'",
        "def va\nva = '2'",
    ] {
        let root = format!("{root}\nsubprojects {{\n{USES}}}");
        let want = (!root.starts_with("def (")).then_some("2");
        assert_eq!(
            row(&gradle(&root, "", ""), A, LEFT).as_deref(),
            want,
            "{root}"
        );
    }
}

/// The same with scripts in Kotlin.
fn kotlin(props: &str, root: &str, a: &str) -> Files<'static> {
    vec![
        ("settings.gradle.kts", "include(\"a\", \"b\")\n".into()),
        ("build.gradle.kts", format!("{root}\n")),
        ("a/build.gradle.kts", a.to_string()),
        ("gradle.properties", props.to_string()),
        ("g.gradle.kts", "extra[\"va\"] = \"2\"\n".into()),
    ]
}

/// A script in Kotlin follows the same rule.
#[test]
fn a_kotlin_script_that_reaches_another_project_makes_its_values_uncertain() {
    const USES: &str = "dependencies { api(\"org.ex:left:${property(\"va\")}\") }\n";
    const A: &str = "a/build.gradle.kts";
    for s in [
        "subprojects.forEach { it.extra[\"va\"] = \"2\" }",
        "for (p in subprojects) { p.extra.set(\"va\", \"2\") }",
        "subprojects.forEach { p -> p.extra.apply { set(\"va\", \"2\") } }",
        "subprojects.forEach { p -> p.run { extra[\"va\"] = \"2\" } }",
        "subprojects.forEach { p -> with(p) { extra[\"va\"] = \"2\" } }",
        "subprojects.forEach { p -> with(p.extra) { set(\"va\", \"2\") } }",
        "fun f(p: Project) { p.extra[\"va\"] = \"2\" }\nsubprojects.forEach { f(it) }",
        "subprojects.forEach { p -> p.apply(from = rootProject.file(\"g.gradle.kts\")) }",
        "subprojects.forEach { p -> p.apply { from(rootProject.file(\"g.gradle.kts\")) } }",
        "apply { from(\"g.gradle.kts\"); to(subprojects) }",
        "subprojects.forEach { p -> (p as ExtensionAware).extra[\"va\"] = \"2\" }",
        "subprojects.forEach { p -> p.the<ExtraPropertiesExtension>().set(\"va\", \"2\") }",
        "subprojects.forEach { p -> mapOf(\"va\" to \"2\").forEach { (k, v) -> p.extra[k] = v } }",
        "subprojects.forEach { project -> project.extra[\"va\"] = \"2\" }",
        "val e = project(\":a\").extra\ne[\"va\"] = \"2\"",
        "subprojects.forEach { p -> p.setProperty(\"va\", \"2\") }",
        "apply(mapOf(\"from\" to \"g.gradle.kts\", \"to\" to subprojects))",
        "fun Project.f() { extra[\"va\"] = \"2\" }\nsubprojects.forEach { it.f() }",
    ] {
        assert_eq!(both(&kotlin("va=1\n", s, USES), A), None, "{s}");
    }
    for s in [
        "extra[\"va\"] = \"2\"",
        "extra.set(\"va\", \"2\")",
        "extra.apply { set(\"va\", \"2\") }",
        "val va by extra(\"2\")",
        "val va = \"2\"",
        "project.extra[\"va\"] = \"2\"",
        "with(extra) { set(\"va\", \"2\") }",
        "run { extra[\"va\"] = \"2\" }",
        "subprojects { val va = \"2\" }",
        "apply(from = \"g.gradle.kts\")",
        "apply(mapOf(\"from\" to \"g.gradle.kts\"))",
        "listOf(\"x\").forEach { extra[\"va\"] = \"2\" }",
        "subprojects.forEach { p -> p.extra[\"vb\"] = \"2\" }",
        "project.apply { extra[\"va\"] = \"2\" }",
    ] {
        let of = both(&kotlin("va=1\n", s, USES), A);
        assert_eq!(of.as_deref(), Some("1"), "{s}");
    }
    // What a block over all of them gives is known.
    let all = kotlin("va=1\n", "subprojects { val va by extra(\"2\") }", USES);
    assert_eq!(both(&all, A).as_deref(), Some("2"));
}

/// `$version` and a variable in Kotlin.
#[test]
fn a_kotlin_name_is_certain_when_one_place_gives_it() {
    const A: &str = "a/build.gradle.kts";
    for (props, root, a, want) in [
        (
            "version=5\n",
            "",
            "version = \"4\"\ndependencies { api(\"org.ex:left:$version\") }\n",
            Some("4"),
        ),
        (
            "",
            "",
            "version = \"4\"\ndependencies { api(\"org.ex:left:$version\") }\n",
            Some("4"),
        ),
        (
            "version=5\n",
            "",
            "dependencies { api(\"org.ex:left:$version\") }\n",
            Some("5"),
        ),
        (
            "",
            "",
            "dependencies { api(\"org.ex:left:$version\") }\n",
            None,
        ),
        (
            "",
            "",
            "version = \"4\"\ndependencies { api(\"org.ex:left:${project.version}\") }\n",
            Some("4"),
        ),
        (
            "",
            "version = \"6\"",
            "dependencies { api(\"org.ex:left:${rootProject.version}\") }\n",
            Some("6"),
        ),
        (
            "",
            "version = \"6\"",
            "dependencies { api(\"org.ex:left:$version\") }\n",
            None,
        ),
        (
            "",
            "allprojects { version = \"6\" }",
            "dependencies { api(\"org.ex:left:$version\") }\n",
            Some("6"),
        ),
        (
            "version=5\n",
            "",
            "dependencies { api(\"org.ex:left:$version\") }\nversion = \"4\"\n",
            Some("5"),
        ),
        (
            "version=5\n",
            "subprojects.forEach { it.version = \"6\" }",
            "dependencies { api(\"org.ex:left:$version\") }\n",
            Some("6"),
        ),
        (
            "",
            "",
            "val version = \"4\"\ndependencies { api(\"org.ex:left:$version\") }\n",
            Some("4"),
        ),
        (
            "",
            "",
            "val version by extra(\"4\")\ndependencies { api(\"org.ex:left:$version\") }\n",
            None,
        ),
        (
            "",
            "",
            "project.version = \"4\"\ndependencies { api(\"org.ex:left:$version\") }\n",
            Some("4"),
        ),
        (
            "",
            "",
            "version = \"3\"\nversion = \"4\"\ndependencies { api(\"org.ex:left:$version\") }\n",
            Some("4"),
        ),
        (
            "va=1\n",
            "",
            "val va = \"2\"\ndependencies { api(\"org.ex:left:$va\") }\n",
            Some("2"),
        ),
        (
            "va=1\n",
            "",
            "dependencies {\n  val va = \"2\"\n  api(\"org.ex:left:$va\")\n}\n",
            Some("2"),
        ),
        (
            "va=1\n",
            "",
            "val (va, z) = listOf(\"2\", \"3\")\ndependencies { api(\"org.ex:left:$va\") }\n",
            None,
        ),
        (
            "va=1\n",
            "",
            "val va: String by project\ndependencies { api(\"org.ex:left:$va\") }\n",
            Some("1"),
        ),
        (
            "va=1\n",
            "",
            "val va by extra { \"2\" }\ndependencies { api(\"org.ex:left:$va\") }\n",
            Some("2"),
        ),
    ] {
        let of = both(&kotlin(props, root, a), A);
        assert_eq!(of.as_deref(), want, "{props} {root} {a}");
    }
}

const POM: &str = "pom.xml";

fn pom(id: &str, body: &str) -> String {
    format!(
        "<project><modelVersion>4.0.0</modelVersion><groupId>g</groupId><artifactId>{id}</artifactId><version>1</version>{body}</project>"
    )
}

/// The POM `id` with the parent `g:r` of `version`.
fn child(id: &str, version: &str, body: &str) -> String {
    format!(
        "<project><modelVersion>4.0.0</modelVersion><parent><groupId>g</groupId><artifactId>r</artifactId><version>{version}</version></parent><artifactId>{id}</artifactId>{body}</project>"
    )
}

/// The dependency on [`LEFT`] with `more`, such as its version.
fn left(more: &str) -> String {
    format!(
        "<dependency><groupId>org.ex</groupId><artifactId>left</artifactId>{more}</dependency>\n"
    )
}

fn version(v: &str) -> String {
    left(&format!("<version>{v}</version>"))
}

fn uses(all: &str) -> String {
    format!("<dependencies>{all}</dependencies>")
}

fn manages(all: &str) -> String {
    format!("<dependencyManagement>{}</dependencyManagement>", uses(all))
}

fn properties(all: &str) -> String {
    format!("<properties>{all}</properties>")
}

fn profile(id: &str, body: &str) -> String {
    format!("<profile><id>{id}</id>{body}</profile>")
}

const ON: &str = "<activation><activeByDefault>true</activeByDefault></activation>";
const FILE: &str = "<activation><file><exists>pom.xml</exists></file></activation>";

/// A POM that uses [`LEFT`] in the version `v` of its properties, which is 1
/// and 7 in the profile `p`, with the `.mvn/maven.config` `config`.
fn with_config(v: &str, config: &str) -> Files<'static> {
    let own = properties("<va>1</va><vb>1</vb>") + &uses(&version(v));
    let gated = profile("p", &properties("<va>7</va>"));
    let body = format!("{own}<profiles>{gated}</profiles>");
    vec![
        (POM, pom("r", &body)),
        (".mvn/maven.config", config.to_string()),
    ]
}

/// Maven adds `.mvn/maven.config` to every command line.
#[test]
fn the_options_of_a_build_give_its_properties() {
    for (config, want) in [
        ("", Some("1")),
        ("-T4\n-B\n", Some("1")),
        ("-Dvb=2", Some("1")),
        ("-Dva=2", Some("2")),
        ("-Dvb=3\n-Dva=2\n", Some("2")),
        ("-Dva=2\r\n", Some("2")),
        ("-D\nva=2", Some("2")),
        ("-D va=2", Some("2")),
        ("-D=va=2", Some("2")),
        ("--define\nva=2", Some("2")),
        ("--define=va=2", Some("2")),
        ("# x\n\n-Dva=2", Some("2")),
        ("# -Dva=2", Some("1")),
        ("\"-Dva=2\"", Some("2")),
        ("-Dva", Some("true")),
        ("-Dva=2\n-Dva=3", Some("3")),
        // Maven 3.9 has one argument for each line, an older one several.
        ("-Dva=2 -Dvb=3", None),
        ("-Dvb=3 -Dva=2", None),
        ("--define va=2", None),
        ("-Dva =2", None),
        // A settings file can give any property a value.
        ("-s\nset.xml", None),
        ("-sset.xml", None),
        ("--settings=set.xml", None),
        ("--settings\nset.xml", None),
        ("-gs\nset.xml", None),
        ("--global-settings=set.xml", None),
        // A profile that is made active.
        ("-Pp", None),
        ("-P p", None),
        ("-P\np", None),
        ("-Pq,p", None),
        ("-P+p", None),
        ("-P?p", None),
        ("--activate-profiles\np", None),
        ("--activate-profiles=p", None),
        ("-Pq", Some("1")),
        ("-P!p", Some("1")),
        ("-P-p", Some("1")),
        ("-Pp\n-Dva=2", Some("2")),
    ] {
        let files = with_config("${va}", config);
        assert_eq!(both(&files, POM).as_deref(), want, "{config:?}");
    }
    // What a POM says of itself is not changed, but its short names are.
    for (v, config, want) in [
        ("${project.version}", "-Dproject.version=9", "1"),
        ("${pom.version}", "-Dpom.version=9", "1"),
        ("${project.version}", "-s\nset.xml", "1"),
        ("${version}", "-Dversion=9", "9"),
        ("${version}", "-Dva=9", "1"),
        ("5", "-s\nset.xml", "5"),
    ] {
        let of = both(&with_config(v, config), POM);
        assert_eq!(of.as_deref(), Some(want), "{v} {config}");
    }
}

/// The options stand above a profile and count in a BOM of the build too.
#[test]
fn the_options_of_a_build_count_for_every_pom() {
    let own = properties("<va>1</va>") + &uses(&version("${va}"));
    let on = profile("p", &format!("{ON}{}", properties("<va>7</va>")));
    let import = "<dependency><groupId>g</groupId><artifactId>bom</artifactId><version>1</version><type>pom</type><scope>import</scope></dependency>";
    let bom = pom(
        "bom",
        &(properties("<va>4</va>") + &manages(&version("${va}"))),
    );
    let config = |c: &str| (".mvn/maven.config", c.to_string());
    let gated = vec![
        (POM, pom("r", &format!("{own}<profiles>{on}</profiles>"))),
        config("-Dva=2"),
    ];
    assert_eq!(both(&gated, POM).as_deref(), Some("2"));
    for (c, want) in [("-Dva=2", "2"), ("-Dvb=2", "4")] {
        let files = vec![
            (POM, pom("r", &(manages(import) + &uses(&left(""))))),
            ("bom/pom.xml", bom.clone()),
            config(c),
        ];
        assert_eq!(both(&files, POM).as_deref(), Some(want), "{c}");
    }
    // Those of a folder count when the build starts there.
    let sub = |more: Files<'static>| {
        let mut files = vec![
            ("a/pom.xml", pom("a", &own)),
            ("a/.mvn/maven.config", "-Dva=2".to_string()),
        ];
        files.extend(more);
        both(&files, "a/pom.xml")
    };
    assert_eq!(sub(vec![]).as_deref(), Some("2"));
    assert_eq!(sub(vec![(POM, pom("r", ""))]), None);
    assert_eq!(sub(vec![config("-Dva=3")]), None);
    // Only so many are looked at, and then no property is certain.
    let nested = |n: usize| {
        let dir = |k: usize| vec!["d"; k].join("/");
        let all = (1..=n).map(|k| {
            (
                format!("{}/.mvn/maven.config", dir(k)),
                "-Dvb=1".to_string(),
            )
        });
        let mut owned: Vec<(String, String)> = all.collect();
        owned.push((format!("{}/pom.xml", dir(n)), pom("a", &own)));
        let out = parse_all(&owned, &[]);
        out.dependencies[0]
            .constraint
            .as_ref()
            .is_some_and(|c| c.parsed)
    };
    assert!(nested(8));
    assert!(!nested(9));
    let many = |n: usize| {
        let config = format!("{}-Dvc=1\n", "-Dvb=1\n".repeat(n - 1));
        both(&with_config("${va}", &config), POM)
    };
    assert_eq!(many(512).as_deref(), Some("1"));
    assert_eq!(many(513), None);
    // Those further up count below.
    let files = vec![("a/pom.xml", pom("a", &own)), config("-Dva=2")];
    assert_eq!(both(&files, "a/pom.xml").as_deref(), Some("2"));
}

/// `-f` names another file in the place of `pom.xml`.
#[test]
fn a_build_of_another_file_is_noted() {
    let noted = |config: &str| {
        let owned = [
            (POM.to_string(), pom("r", "")),
            ("a/pom.xml".to_string(), pom("a", "")),
            (".mvn/maven.config".to_string(), config.to_string()),
        ];
        let of = super::tests::notes_of(&owned);
        of.iter().any(|p| p == ".mvn/maven.config")
    };
    for c in [
        "-f\nx.xml",
        "-fx.xml",
        "--file=x.xml",
        "--file\nx.xml",
        "-fb",
    ] {
        assert!(noted(c), "{c}");
    }
    for c in [
        "-fae",
        "-ff",
        "-fn",
        "-f\npom.xml",
        "-fa/pom.xml",
        "-fa",
        "-B",
    ] {
        assert!(!noted(c), "{c}");
    }
}

/// Maven takes the POM above only when it has the version that is named.
#[test]
fn a_parent_of_an_unknown_version_is_not_certain() {
    let root = |v: &str, props: &str| {
        let body = properties(props) + &manages(&version("5"));
        pom("r", &body).replace("<version>1<", &format!("<version>{v}<"))
    };
    let run = |has: &str, props: &str, want: &str, config: &str| {
        let files = vec![
            (POM, root(has, props)),
            ("a/pom.xml", child("a", want, &uses(&left("")))),
            (".mvn/maven.config", config.to_string()),
        ];
        both(&files, "a/pom.xml")
    };
    let rev = "<revision>1</revision>";
    for (has, props, want, config, certain) in [
        ("1", "", "1", "", true),
        ("${revision}", rev, "${revision}", "", true),
        ("${revision}", rev, "1", "", true),
        ("${revision}", rev, "3", "", false),
        ("${revision}", "", "3", "-Drevision=1", false),
        ("${revision}", "", "${revision}", "-Drevision=1", true),
        ("${revision}", rev, "4", "-Drevision=4", true),
        ("${revision}", "", "3", "", false),
        ("${revision}", "", "1", "-Drevision=1 -Dx=2", false),
        ("${revision}", "", "1", "-Dx=2 -Drevision=1", false),
        ("${revision}", "", "${revision}", "-Drevision=1 -Dx=2", true),
        ("1", "", "3", "", false),
        ("1", "", "[1,2)", "", true),
        ("1", "", "[2,3)", "", false),
    ] {
        let of = run(has, props, want, config);
        let of = of.as_deref();
        assert_eq!(of, certain.then_some("5"), "{has} {props} {want} {config}");
    }
}

/// Of two entries for one package the last counts, also in a profile.
#[test]
fn a_dependency_that_a_profile_has_twice_is_not_certain() {
    // Each row by its line, as `(version, whether it is certain)`.
    let rows = |body: &str| {
        let owned = [(POM.to_string(), pom("r", body))];
        let out = parse_all(&owned, &[]);
        let of = out.dependencies.iter().map(|d| {
            let c = d.constraint.as_ref().expect("a version");
            (c.raw.clone(), c.parsed)
        });
        of.collect::<Vec<_>>()
    };
    let has = |v: &str| uses(&version(v));
    let gate = |id: &str, on: &str, body: &str| profile(id, &format!("{on}{body}"));
    let managed = |v: &str| manages(&version(v));
    let plain = uses(&left(""));
    let twice = uses(&(version("1") + &version("2")));
    let same = uses(&(version("1") + &version("1")));
    let no = |v: &str| (v.to_string(), false);
    let yes = |v: &str| (v.to_string(), true);
    for (all, want) in [
        (gate("p", ON, &twice), vec![no("1"), no("2")]),
        (gate("p", "", &twice), vec![no("1"), no("2")]),
        (gate("p", ON, &same), vec![yes("1"), yes("1")]),
        // A later profile stands above, when both can be active.
        (
            gate("p", FILE, &has("1")) + &gate("q", FILE, &has("2")),
            vec![no("1"), yes("2")],
        ),
        (
            gate("p", FILE, &has("1")) + &gate("q", "", &has("2")),
            vec![yes("1"), yes("2")],
        ),
        (
            gate("p", FILE, &has("1")) + &gate("q", FILE, &has("1")),
            vec![yes("1"), yes("1")],
        ),
        // So does what it manages.
        (
            gate("p", FILE, &(managed("1") + &plain)) + &gate("q", FILE, &managed("2")),
            vec![no("1")],
        ),
        (
            gate("p", FILE, &(managed("1") + &plain)) + &gate("q", "", &managed("2")),
            vec![yes("1")],
        ),
        (
            gate("q", FILE, &managed("2")) + &gate("p", FILE, &(managed("1") + &plain)),
            vec![yes("1")],
        ),
    ] {
        let body = format!("<profiles>{all}</profiles>");
        assert_eq!(rows(&body), want, "{all}");
        // The facts of the same profile.
        let files = vec![(POM, pom("r", &body))];
        let first = profile_fact(&files, "p");
        let known = want[0].1.then(|| want[0].0.clone());
        assert_eq!(first, known, "{all}");
    }
}

/// The value of [`LEFT`] in the profile `id` of [`POM`], by the build facts.
fn profile_fact(files: &Files<'_>, id: &str) -> Option<String> {
    let all = facts_of(files);
    let m = all.iter().find(|m| m.manifest_path == POM)?;
    let cond = format!("profile:{id}");
    let f = m.facts.iter().find(|f| f.condition.as_ref() == Some(&cond));
    select_all(&m.sources, f?, Slot::Declared)?.value
}

/// The row of a package that can have another name says so itself.
#[test]
fn a_row_whose_name_is_in_doubt_is_marked() {
    let run = |name: &str, gated: &str| {
        let on = profile("p", &format!("{ON}{}", properties(gated)));
        let dep = format!(
            "<dependency><groupId>org.ex</groupId><artifactId>{name}</artifactId><version>1</version></dependency>"
        );
        let body = properties("<n>left</n>") + &uses(&dep) + &format!("<profiles>{on}</profiles>");
        let out = parse_all(&[(POM.to_string(), pom("r", &body))], &[]);
        let row = out.dependencies[0].clone();
        assert_eq!(row.coordinate.name, LEFT);
        matches!(row.target, crate::model::Resolution::Unresolved { reason } if reason.contains("another one"))
    };
    assert!(run("${n}", "<n>right</n>"));
    assert!(!run("${n}", "<n>left</n>"));
    assert!(!run("${n}", "<m>right</m>"));
    assert!(!run("left", "<n>right</n>"));
}

/// A profile that declares a dependency again does not have the version of
/// the POM, also when it changes a property of that.
#[test]
fn a_profile_replaces_what_the_pom_declares() {
    let body = |gated: &str| {
        let on = profile("p", &format!("{ON}{}{gated}", properties("<va>8</va>")));
        let own = properties("<va>2</va>") + &manages(&version("5")) + &uses(&version("1.${va}"));
        vec![(POM, pom("r", &format!("{own}<profiles>{on}</profiles>")))]
    };
    let values = |files: &Files<'_>| {
        let all = facts_of(files);
        let of = all[0].facts.iter().filter(|f| f.role == Role::Direct);
        let of = of.filter(|f| f.condition.is_some());
        let of = of.filter_map(|f| select_all(&all[0].sources, f, Slot::Declared)?.value);
        of.collect::<Vec<_>>()
    };
    assert_eq!(values(&body("")), ["1.8"]);
    assert_eq!(values(&body(&uses(&left("")))), ["5"]);
    assert_eq!(values(&body(&uses(&version("6")))), ["6"]);
}

/// A class of the build logic sets a property of the project that it gets,
/// and the script of the build logic only one of its own.
#[test]
fn the_build_logic_can_give_a_project_a_value() {
    let run = |path: &'static str, code: &str| {
        let mut files = gradle("", USES, "");
        files.push((path, code.to_string()));
        both(&files, A)
    };
    const CLASS: &str = "buildSrc/src/main/groovy/P.groovy";
    let plugin = |body: &str| {
        format!("class P implements Plugin<Project> {{ void apply(Project project) {{ {body} }} }}")
    };
    for (body, want) in [
        ("project.va = '2'", None),
        ("project.ext.va = '2'", None),
        ("project.ext { va = '2' }", None),
        ("project.vb = '2'", Some("1")),
        ("this.va = '2'", Some("1")),
        ("p.va = '2'", None),
        ("thing.va = '2'", Some("1")),
    ] {
        assert_eq!(run(CLASS, &plugin(body)).as_deref(), want, "{body}");
    }
    let script = "[project].each { it.ext { va = '2' } }\n";
    let of = run("buildSrc/build.gradle", script);
    assert_eq!(of.as_deref(), Some("1"));
}

/// A catalog with a name of its own, and code that gets the container of
/// them.
#[test]
fn a_catalog_can_be_changed_from_anywhere_in_the_settings() {
    let run = |settings: &str, api: &str| {
        let more = format!("dependencyResolutionManagement {{ {settings} }}");
        let mut files = gradle("", &format!("dependencies {{ api {api} }}\n"), &more);
        files.push(("gradle/libs.versions.toml", CATALOG.into()));
        files.push(("gradle/m.versions.toml", CATALOG.into()));
        files.push(("gradle/n.versions.toml", CATALOG.replace("'1'", "'3'")));
        both(&files, A)
    };
    const FROM: &str = "from(files('gradle/m.versions.toml'))";
    const OTHER: &str = "from(files('gradle/n.versions.toml'))";
    let one = |body: &str| format!("versionCatalogs {{ create('more') {{ {body} }} }}");
    for (body, want) in [
        (FROM.to_string(), Some("1")),
        (format!("{FROM}; version('x1', '2')"), None),
        (format!("{FROM}; library('left', 'org.ex:left:2')"), None),
        (format!("{FROM}; library('l', 'org.ex:left:2')"), Some("1")),
        (
            format!("if (System.getProperty('q')) {{ {FROM} }} else {{ {OTHER} }}"),
            None,
        ),
        (format!("if (System.getProperty('q')) {{ {FROM} }}"), None),
        (format!("{FROM}; {OTHER}"), None),
        (format!("{FROM}; more(delegate)"), None),
        (format!("{FROM}; ext.b = it"), None),
    ] {
        assert_eq!(run(&one(&body), "more.left").as_deref(), want, "{body}");
    }
    for s in [
        "versionCatalogs.all { version('x1', '2') }",
        "versionCatalogs { ext.c = it }",
        "getVersionCatalogs().all { version('x1', '2') }",
    ] {
        assert_eq!(run(s, "libs.left"), None, "{s}");
    }
    // By a plugin of the build logic.
    let mut files = gradle("", "dependencies { api libs.left }\n", "");
    files.push(("gradle/libs.versions.toml", CATALOG.into()));
    assert_eq!(both(&files, A).as_deref(), Some("1"));
    files.push((
        "build-logic/src/main/groovy/S.groovy",
        "class S implements Plugin<Settings> { void apply(Settings s) { s.dependencyResolutionManagement { x(it) } } }"
            .into(),
    ));
    assert_eq!(both(&files, A), None);
}

/// The options stand above the property of a profile for its own
/// dependencies too, and a name that they can change is noted below.
#[test]
fn the_options_of_a_build_stand_above_a_profile() {
    let own = properties("<va>7</va>") + &uses(&version("${va}"));
    let gated = profile("p", &format!("{ON}{own}"));
    let run = |config: &str| {
        let files = vec![
            (POM, pom("r", &format!("<profiles>{gated}</profiles>"))),
            (".mvn/maven.config", config.to_string()),
        ];
        let of = row(&files, POM, LEFT);
        assert_eq!(of, profile_fact(&files, "p"), "{config}");
        of
    };
    assert_eq!(run("").as_deref(), Some("7"));
    assert_eq!(run("-Dva=2").as_deref(), Some("2"));
    // Also when another profile gives one more value.
    let other = profile("q", &format!("{FILE}{}", properties("<va>9</va>")));
    for (config, want) in [("", None), ("-Dva=2", Some("2"))] {
        let body = format!("<profiles>{gated}{other}</profiles>");
        let files = vec![
            (POM, pom("r", &body)),
            (".mvn/maven.config", config.to_string()),
        ];
        assert_eq!(row(&files, POM, LEFT).as_deref(), want, "{config}");
        assert_eq!(profile_fact(&files, "p").as_deref(), want, "{config}");
    }
    let dep = "<dependency><groupId>org.ex</groupId><artifactId>${n}</artifactId><version>1</version></dependency>";
    let noted = |config: &str| {
        let root = pom("r", &(properties("<n>left</n>") + &uses(dep)));
        let owned = [
            (POM.to_string(), root),
            ("a/pom.xml".to_string(), child("a", "1", "")),
            (".mvn/maven.config".to_string(), config.to_string()),
        ];
        let of = super::tests::notes_of(&owned);
        of.iter().any(|p| p == "a/pom.xml")
    };
    assert!(!noted("-Dva=1"));
    assert!(noted("-s\nset.xml"));
}

/// The same for what the POM manages: the entry of a profile stands, and one
/// that a profile of the parent replaces is not known.
#[test]
fn a_managed_version_in_a_profile_is_that_of_the_last_entry() {
    let gate = |id: &str, all: &str| {
        let on = profile(id, &format!("{ON}{all}"));
        format!("<profiles>{on}</profiles>")
    };
    let value = |root: &str, a: &str| {
        let files = vec![(POM, pom("r", root)), ("a/pom.xml", child("a", "1", a))];
        let all = facts_of(&files);
        let m = all.iter().find(|m| m.manifest_path == "a/pom.xml");
        let m = m.expect("the module");
        let mut of = m.facts.iter().filter(|f| f.role == Role::Managed);
        let f = of.find(|f| f.condition.as_deref() == Some("profile:p"));
        select_all(&m.sources, f?, Slot::Declared)?.value
    };
    let entry = properties("<va>2</va>") + &manages(&version("1.${va}"));
    let eight = properties("<va>8</va>");
    let p = gate("p", &eight);
    assert_eq!(value(&entry, &p).as_deref(), Some("1.8"));
    let other = entry.clone() + &gate("q", &manages(&version("3")));
    assert_eq!(value(&other, &p), None);
    let own = entry.clone() + &gate("p", &(eight + &manages(&version("6"))));
    assert_eq!(value("", &own).as_deref(), Some("6"));
}

/// The version that the Kotlin plugin gives `kotlin("stdlib")` hangs on the
/// settings and on constants of the build logic in the same way.
#[test]
fn the_version_of_the_kotlin_plugin_is_judged_like_the_others() {
    const A: &str = "a/build.gradle.kts";
    const STDLIB: &str = "dependencies { api(kotlin(\"stdlib\")) }\n";
    let run = |settings: &str, a: &str, more: Files<'static>, name: &str| {
        let mut files = kotlin("", "", a);
        files[0].1 = format!("{settings}\ninclude(\"a\")\n");
        files.extend(more);
        fact(&files, A, name)
    };
    let stdlib = "org.jetbrains.kotlin:kotlin-stdlib";
    let plugins =
        "pluginManagement { plugins { id(\"org.jetbrains.kotlin.jvm\") version \"$kv\" } }";
    for (vars, want) in [
        ("val kv = \"1.9\"", Some("1.9")),
        ("var kv = \"1.9\"\nif (x) { kv = \"2.0\" }", None),
        ("var kv = \"1.9\"\nkv += \"0\"", None),
    ] {
        let of = run(&format!("{vars}\n{plugins}"), STDLIB, vec![], stdlib);
        assert_eq!(of.as_deref(), want, "{vars}");
    }
    let toml = "[versions]\nk = '1.9'\n[plugins]\nkt = { id = 'org.jetbrains.kotlin.jvm', version.ref = 'k' }\n";
    let a = format!("plugins {{ alias(libs.plugins.kt) }}\n{STDLIB}");
    for (alias, want) in [("other", Some("1.9")), ("k", None)] {
        let s = format!(
            "dependencyResolutionManagement {{ versionCatalogs {{ all {{ version(\"{alias}\", \"2.0\") }} }} }}"
        );
        let more = vec![("gradle/libs.versions.toml", toml.to_string())];
        assert_eq!(run(&s, &a, more, stdlib).as_deref(), want, "{alias}");
    }
    let uses = "dependencies { api(\"org.ex:left:${Versions.left}\") }\n";
    let object = |v: &str| format!("object Versions {{\n  const val left = \"{v}\"\n}}\n");
    for (second, want) in [("1", Some("1")), ("2", None)] {
        let more = vec![
            ("buildSrc/src/main/kotlin/A.kt", object("1")),
            ("buildSrc/src/main/kotlin/B.kt", object(second)),
        ];
        assert_eq!(run("", uses, more, LEFT).as_deref(), want, "{second}");
    }
    // A variable of the script hides the object.
    let more = vec![("buildSrc/src/main/kotlin/A.kt", object("1"))];
    let hidden = format!("val Versions = f()\n{uses}");
    assert_eq!(run("", &hidden, more, LEFT), None);
}

/// What the root script does to a project once that is evaluated is there for
/// the projects below it.
#[test]
fn a_parent_can_be_changed_before_its_children_run() {
    let run = |root: &str| {
        let files = vec![
            ("settings.gradle", "include 'a', 'a:in'\n".to_string()),
            ("build.gradle", format!("{root}\n")),
            ("a/build.gradle", "ext.va = '1'\n".into()),
            ("a/in/build.gradle", USES.into()),
        ];
        both(&files, "a/in/build.gradle")
    };
    assert_eq!(run("").as_deref(), Some("1"));
    for s in [
        "project(':a').afterEvaluate { it.ext.va = '2' }",
        "subprojects.each { p -> p.afterEvaluate { q -> q.ext.va = '2' } }",
    ] {
        assert_eq!(run(s), None, "{s}");
    }
}

/// A script of the build logic gives a version to the projects that have it.
#[test]
fn a_convention_script_can_give_the_version() {
    let run = |a: &str| {
        let mut files = gradle("", a, "");
        files.retain(|f| f.0 != "gradle.properties");
        files.push(("gradle.properties", "version=5\n".into()));
        files.push((
            "buildSrc/src/main/groovy/conv.gradle",
            "version = '4'\n".into(),
        ));
        both(&files, A)
    };
    const USES: &str = "dependencies { api \"org.ex:left:$version\" }\n";
    assert_eq!(run(USES).as_deref(), Some("5"));
    let first = run(&format!("plugins {{ id 'conv' }}\n{USES}"));
    assert_eq!(first.as_deref(), Some("4"));
}

/// A build in a folder has its own catalog.
#[test]
fn the_nearest_catalog_counts() {
    let uses = "dependencies { api libs.left }\n";
    let mut files = gradle("", uses, "");
    files.push(("gradle/libs.versions.toml", CATALOG.into()));
    files.push(("sub/settings.gradle", "include 'x'\n".into()));
    files.push(("sub/x/build.gradle", uses.into()));
    assert_eq!(both(&files, "sub/x/build.gradle").as_deref(), Some("1"));
    let own = CATALOG.replace("'1'", "'3'");
    files.push(("sub/gradle/libs.versions.toml", own));
    assert_eq!(both(&files, "sub/x/build.gradle").as_deref(), Some("3"));
    assert_eq!(both(&files, A).as_deref(), Some("1"));
}

/// The import of the BOM `g:{id}` in its version 1.
fn import(id: &str) -> String {
    format!(
        "<dependency><groupId>g</groupId><artifactId>{id}</artifactId><version>1</version><type>pom</type><scope>import</scope></dependency>"
    )
}

/// The parent `x:m:1`, which is in no file of the build.
const AWAY: &str =
    "<parent><groupId>x</groupId><artifactId>m</artifactId><version>1</version></parent>";

/// The POMs `all`, each in a folder of its name, and `r` at the top.
fn poms(all: &[(&'static str, String)]) -> Files<'static> {
    let at = |id: &str| match id {
        "r" => POM,
        "b1" => "b1/pom.xml",
        "b2" => "b2/pom.xml",
        "b3" => "b3/pom.xml",
        _ => "p/pom.xml",
    };
    all.iter().map(|(id, b)| (at(id), pom(id, b))).collect()
}

/// A parent or a BOM that is not here stands above every import that comes
/// after it, also when an imported BOM has it. What the POM or its parent
/// manages itself stands above that.
#[test]
fn what_is_not_here_can_manage_what_a_later_import_does() {
    let two = || ("b2", manages(&version("2")));
    let use_it = uses(&left(""));
    let parent = |id: &str| {
        format!(
            "<parent><groupId>g</groupId><artifactId>{id}</artifactId><version>1</version></parent>"
        )
    };
    let none = manages(&import("none"));
    let root = |more: &str, all: &[&str]| {
        let all: String = all.iter().map(|i| import(i)).collect();
        ("r", format!("{more}{}{use_it}", manages(&all)))
    };
    type Case<'c> = (&'c str, Vec<(&'static str, String)>, Option<&'c str>);
    let cases: Vec<Case<'_>> = vec![
        ("no parent", vec![root("", &["b2"]), two()], Some("2")),
        ("the parent", vec![root(AWAY, &["b2"]), two()], None),
        (
            "the parent of the parent",
            vec![root(&parent("p"), &["b2"]), ("p", AWAY.into()), two()],
            None,
        ),
        (
            "a parent that is here",
            vec![root(&parent("p"), &["b2"]), ("p", String::new()), two()],
            Some("2"),
        ),
        (
            "the parent of an earlier BOM",
            vec![root("", &["b1", "b2"]), ("b1", AWAY.into()), two()],
            None,
        ),
        (
            "the parent of a later BOM",
            vec![root("", &["b2", "b1"]), ("b1", AWAY.into()), two()],
            Some("2"),
        ),
        (
            "an import of an earlier BOM",
            vec![root("", &["b1", "b2"]), ("b1", none.clone()), two()],
            None,
        ),
        (
            "an import of a later BOM",
            vec![root("", &["b2", "b1"]), ("b1", none.clone()), two()],
            Some("2"),
        ),
        (
            "the parent of the parent of an earlier BOM",
            vec![
                root("", &["b1", "b2"]),
                ("b1", parent("p")),
                ("p", AWAY.into()),
                two(),
            ],
            None,
        ),
        (
            "the parent of a BOM in an earlier BOM",
            vec![
                root("", &["b1", "b2"]),
                ("b1", manages(&import("b3"))),
                ("b3", AWAY.into()),
                two(),
            ],
            None,
        ),
        (
            "an import of a BOM in an earlier BOM",
            vec![
                root("", &["b1", "b2"]),
                ("b1", manages(&import("b3"))),
                ("b3", none.clone()),
                two(),
            ],
            None,
        ),
        // The doubt is in the BOM that has the version.
        (
            "the parent of the BOM, which imports it",
            vec![
                root("", &["b1"]),
                ("b1", format!("{AWAY}{}", manages(&import("b2")))),
                two(),
            ],
            None,
        ),
        (
            "an earlier import of the BOM",
            vec![
                root("", &["b1"]),
                ("b1", manages(&(import("none") + &import("b2")))),
                two(),
            ],
            None,
        ),
        (
            "the parent of the BOM, which manages it",
            vec![
                root("", &["b1"]),
                ("b1", format!("{AWAY}{}", manages(&version("2")))),
            ],
            Some("2"),
        ),
        (
            "the POM manages it",
            vec![(
                "r",
                format!(
                    "{AWAY}{}{use_it}",
                    manages(&(import("none") + &version("2")))
                ),
            )],
            Some("2"),
        ),
        (
            "the parent manages it, whose parent is not here",
            vec![
                root(&parent("p"), &["none"]),
                ("p", format!("{AWAY}{}", manages(&version("2")))),
            ],
            Some("2"),
        ),
    ];
    for (name, all, want) in cases {
        assert_eq!(both(&poms(&all), POM).as_deref(), want, "{name}");
    }
}

/// What makes the version of an inner BOM uncertain does so in every POM
/// that takes it from there.
#[test]
fn the_doubt_of_an_inner_bom_reaches_the_pom_that_uses_it() {
    let above = |v: &str| {
        format!(
            "<parent><groupId>g</groupId><artifactId>p</artifactId><version>{v}</version></parent>"
        )
    };
    let on = profile("on", &format!("{ON}{}", manages(&version("3"))));
    let gated = format!("{}<profiles>{on}</profiles>", manages(&version("2")));
    let two = manages(&version("2"));
    for (inner, want) in [
        (format!("{two}{}", above("1")), Some("2")),
        (above("1"), Some("5")),
        // The parent that is here has another version.
        (above("7"), None),
        (gated, None),
        (manages(&(version("2") + &version("3"))), None),
        (
            properties("<va>2</va>") + &manages(&version("${va}")),
            Some("2"),
        ),
        (manages(&version("${va}")), None),
    ] {
        let p = ("p", manages(&version("5")));
        let direct = poms(&[
            ("r", manages(&import("b1")) + &uses(&left(""))),
            ("b1", inner.clone()),
            p.clone(),
        ]);
        assert_eq!(both(&direct, POM).as_deref(), want, "{inner}");
        let through = poms(&[
            ("r", manages(&import("b2")) + &uses(&left(""))),
            ("b2", manages(&import("b1"))),
            ("b1", inner.clone()),
            p,
        ]);
        assert_eq!(both(&through, POM).as_deref(), want, "in two: {inner}");
    }
}

/// `${project.version}` is what the POM says of itself, whatever property
/// has that name. `${version}` is that only when no property has the name.
#[test]
fn a_short_name_is_that_of_a_property_first() {
    let own = |v: &str, props: &str| properties(props) + &uses(&version(v));
    for (v, props, want) in [
        ("${version}", "", Some("1")),
        ("${version}", "<version>9</version>", Some("9")),
        ("${groupId}", "", Some("g")),
        ("${groupId}", "<groupId>9</groupId>", Some("9")),
        ("${artifactId}", "", Some("r")),
        ("${artifactId}", "<artifactId>9</artifactId>", Some("9")),
        (
            "${project.version}",
            "<project.version>9</project.version>",
            Some("1"),
        ),
        ("${pom.version}", "<pom.version>9</pom.version>", Some("1")),
        ("${pom.groupId}", "<pom.groupId>9</pom.groupId>", Some("g")),
        // There is no parent, so this is a property like any other.
        (
            "${project.parent.version}",
            "<project.parent.version>9</project.parent.version>",
            None,
        ),
        (
            "${parent.version}",
            "<parent.version>9</parent.version>",
            Some("9"),
        ),
        ("${parent.version}", "", None),
        // Other parts of the POM are not read, and neither is what Maven
        // sets itself.
        ("${project.url}", "<project.url>9</project.url>", None),
        ("${packaging}", "<packaging>9</packaging>", None),
        ("${packaging}", "", None),
        ("${basedir}", "<basedir>9</basedir>", None),
        (
            "${project.x.version}",
            "<project.x.version>9</project.x.version>",
            Some("9"),
        ),
    ] {
        let files = vec![(POM, pom("r", &own(v, props)))];
        assert_eq!(both(&files, POM).as_deref(), want, "{v} {props}");
    }
    // A profile gives such a property too.
    for (name, want) in [("version", None), ("project.version", Some("1"))] {
        let on = profile(
            "on",
            &format!("{ON}{}", properties(&format!("<{name}>9</{name}>"))),
        );
        let body = own(&format!("${{{name}}}"), "") + &format!("<profiles>{on}</profiles>");
        let files = vec![(POM, pom("r", &body))];
        assert_eq!(both(&files, POM).as_deref(), want, "{name} in a profile");
        let inner = format!(
            "<profiles>{}</profiles>",
            profile(
                "p",
                &(properties(&format!("<{name}>9</{name}>"))
                    + &uses(&version(&format!("${{{name}}}"))))
            )
        );
        let files = vec![(POM, pom("r", &inner))];
        let want = if name == "version" { "9" } else { "1" };
        assert_eq!(row(&files, POM, LEFT).as_deref(), Some(want), "{name}");
        assert_eq!(profile_fact(&files, "p").as_deref(), Some(want), "{name}");
    }
}

/// The property can be one of a parent, and a BOM has its own.
#[test]
fn a_short_name_can_be_a_property_of_a_parent() {
    let nine = properties("<version>9</version>");
    let short = uses(&version("${version}"));
    let under = |root: &str, body: &str| {
        let files = vec![(POM, pom("r", root)), ("a/pom.xml", child("a", "1", body))];
        both(&files, "a/pom.xml")
    };
    assert_eq!(under(&nine, &short).as_deref(), Some("9"));
    assert_eq!(under("", &short).as_deref(), Some("1"));
    assert_eq!(under(AWAY, &short), None);
    assert_eq!(under(&(nine.clone() + AWAY), &short).as_deref(), Some("9"));
    let long = uses(&version("${project.version}"));
    assert_eq!(under(AWAY, &long).as_deref(), Some("1"));
    let above = uses(&version("${project.parent.version}"));
    assert_eq!(under(AWAY, &above).as_deref(), Some("1"));
    // An own property that is found first settles it.
    let mine = properties("<version>8</version>") + &short;
    assert_eq!(under(AWAY, &mine).as_deref(), Some("8"));

    let bom = |root: &str, b: &str| {
        let root = format!("{root}{}{}", manages(&import("b1")), uses(&left("")));
        both(&poms(&[("r", root), ("b1", b.to_string())]), POM)
    };
    let short = manages(&version("${version}"));
    assert_eq!(bom("", &short).as_deref(), Some("1"));
    assert_eq!(bom(&nine, &short).as_deref(), Some("1"));
    assert_eq!(bom("", &(nine + &short)).as_deref(), Some("9"));
    assert_eq!(bom("", &(AWAY.to_string() + &short)), None);
}

/// Maven merges what a parent and a child manage by the way that a name is
/// written, and then takes the last entry for one name.
#[test]
fn a_name_that_is_written_in_two_ways_is_not_certain() {
    let entry = |g: &str, v: &str| {
        format!(
            "<dependency><groupId>{g}</groupId><artifactId>left</artifactId><version>{v}</version></dependency>"
        )
    };
    let run = |root: &str, a: &str| {
        let files = vec![
            (POM, pom("r", &(properties("<ga>org.ex</ga>") + root))),
            (
                "a/pom.xml",
                child("a", "1", &format!("{a}{}", uses(&left("")))),
            ),
        ];
        both(&files, "a/pom.xml")
    };
    let (short, long) = (
        |v| manages(&entry("${ga}", v)),
        |v| manages(&entry("org.ex", v)),
    );
    // Maven has 3 for the first two.
    assert_eq!(run(&long("3"), &short("2")), None);
    assert_eq!(run(&short("3"), &long("2")), None);
    assert_eq!(run(&short("2"), &long("2")).as_deref(), Some("2"));
    assert_eq!(run(&long("3"), &long("2")).as_deref(), Some("2"));
    assert_eq!(run(&short("3"), &short("2")).as_deref(), Some("2"));
    // A name that is not known fits each that has the same known part.
    let vague = |g: &str, a: &str| {
        manages(&format!(
            "<dependency><groupId>{g}</groupId><artifactId>{a}</artifactId><version>3</version></dependency>"
        ))
    };
    for (g, a, want) in [
        ("${none}", "left", None),
        ("org.ex", "${none}", None),
        ("${none}", "right", Some("2")),
        ("org.ey", "${none}", Some("2")),
    ] {
        assert_eq!(run(&vague(g, a), &long("2")).as_deref(), want, "{g}:{a}");
        // In a BOM it stands below the POM, and not below other BOMs.
        let of = |own: &str, more: &str| {
            let all = manages(&format!("{}{}{more}", import("b1"), import("b2")));
            both(
                &poms(&[
                    ("r", format!("{all}{}", uses(&left("")))),
                    ("b1", vague(g, a)),
                    ("b2", own.to_string()),
                ]),
                POM,
            )
        };
        assert_eq!(of(&long("2"), "").as_deref(), want, "{g}:{a}");
        assert_eq!(of("", &entry("org.ex", "2")).as_deref(), Some("2"));
    }
    // Only so many are compared.
    let many = |n: usize| {
        let all: String = (0..n)
            .map(|i| format!("<dependency><groupId>${{none}}</groupId><artifactId>x{i}</artifactId><version>3</version></dependency>"))
            .collect();
        run(&manages(&all), &long("2"))
    };
    assert_eq!(many(32).as_deref(), Some("2"));
    assert_eq!(many(33), None);
}

/// A type that can be another one takes another version.
#[test]
fn a_type_in_doubt_makes_a_managed_version_uncertain() {
    let jar = |t: &str| left(&format!("<type>{t}</type>"));
    let all = manages(&(version("1") + &left("<version>2</version><type>test-jar</type>")));
    let on = |t: &str| {
        let on = profile("on", &format!("{ON}{}", properties(&format!("<t>{t}</t>"))));
        let body = properties("<t>jar</t>") + &all + &uses(&jar("${t}"));
        let files = vec![(POM, pom("r", &format!("{body}<profiles>{on}</profiles>")))];
        row(&files, POM, LEFT)
    };
    assert_eq!(on("jar").as_deref(), Some("1"));
    assert_eq!(on("test-jar"), None);
}

/// A cross-project block gives its value only when it gets to it. Gradle has
/// 1, from the property file, where the block does not.
#[test]
fn a_shared_value_counts_when_its_statement_always_runs() {
    let sets = ["ext.va = '2'", "ext { va = '2' }", "ext.set('va', '2')"];
    let forms = [
        ("SET", Some("2")),
        ("p -> SET", Some("2")),
        ("SET\nif (it.name == 'b') return", Some("2")),
        ("if (it.name == 'b') { println 'b' }\nSET", Some("2")),
        ("def f = { return 1 }\nSET", Some("2")),
        ("for (x in [1]) { if (x) break }\nSET", Some("2")),
        ("if (it.name == 'b') SET", None),
        ("if (it.name == 'b')\nSET", None),
        ("if (it.name == 'b' ||\n it.name == 'c')\nSET", None),
        ("if (it.path != ':')\nif (it.name == 'b')\nSET", None),
        ("if (it.name != 'b') { } else SET", None),
        ("if (it.name != 'b') { } else if (it.name == 'b') SET", None),
        ("if (it.name != 'b') { }\nelse\nSET", None),
        ("for (x in (it.name == 'b' ? [1] : [])) SET", None),
        ("while (false) SET", None),
        ("if (it.name == 'a') return\nSET", None),
        ("if (it.name == 'a') { return }\nSET", None),
        ("if (it.name == 'a') return;SET", None),
        ("for (x in [1]) { if (it.name == 'a') return }\nSET", None),
    ];
    for all in ["allprojects", "subprojects"] {
        for (form, want) in forms {
            for set in sets {
                let s = format!("{all} {{ {} }}", form.replace("SET", set));
                let of = both(&gradle(&s, USES, ""), A);
                assert_eq!(of.as_deref(), want, "{s}");
            }
        }
    }
    for s in [
        "subprojects { it.name == 'b' && (ext.set('va', '2')) }",
        "subprojects { it.name == 'b' ? (ext.set('va', '2')) : 1 }",
        "subprojects { it.name == 'a' || (ext.set('va', '2')) }",
        "if (false) subprojects { ext.va = '2' }",
        "if (false)\nsubprojects { ext { va = '2' } }",
        "if (project.hasProperty('x')) return\nsubprojects { ext.va = '2' }",
    ] {
        assert_eq!(both(&gradle(s, USES, ""), A), None, "{s}");
    }
    // In Groovy this gives the variable a value, and Gradle has 1. It is read as
    // the property.
    let s = "def va = '3'\nsubprojects { ext { va = '2' } }";
    assert_eq!(both(&gradle(s, USES, ""), A).as_deref(), Some("2"));
    // The version that every project has.
    let uses = "dependencies { api \"org.ex:left:$version\" }\n";
    for (s, want) in [
        ("allprojects { version = '2' }", Some("2")),
        ("allprojects { version '2' }", Some("2")),
        (
            "allprojects { if (it.name == 'b') version = '2' }",
            Some("1"),
        ),
        ("allprojects { if (it.name == 'b') version '2' }", Some("1")),
        (
            "allprojects { if (it.name == 'a') return\nversion = '2' }",
            Some("1"),
        ),
    ] {
        let mut files = gradle(s, uses, "");
        files[4].1 = "version=1\n".into();
        assert_eq!(both(&files, A).as_deref(), want, "{s}");
    }
}

/// The same in the script of the project itself.
#[test]
fn a_value_behind_a_branch_without_brackets_is_not_certain() {
    for (form, want) in [
        ("SET", Some("2")),
        ("if (true) { println 1 }\nSET", Some("2")),
        ("if (true) println 1\nSET", Some("2")),
        ("if (name == 'z') SET", None),
        ("if (name == 'z')\nSET", None),
        ("if (name == 'z') {\n} else\nSET", None),
        ("if (path != ':')\nif (name == 'z')\nSET", None),
        ("for (x in []) SET", None),
        ("while (false) SET", None),
    ] {
        for set in ["ext.va = '2'", "ext { va = '2' }", "project.ext.va = '2'"] {
            let own = form.replace("SET", set);
            let script = format!("{own}\n{USES}");
            assert_eq!(both(&gradle("", &script, ""), A).as_deref(), want, "{own}");
        }
    }
    // A variable of the script hides the property of its name.
    let hides = format!("def va = '3'\next {{ va = '2' }}\n{USES}");
    assert_eq!(both(&gradle("", &hides, ""), A), None);
    // So it does in a block for other projects, where Gradle has 3.
    let uses = "subprojects { dependencies { api \"org.ex:left:$va\" } }";
    for (first, want) in [
        ("ext.va = '1'\ndef va = '3'", Some("3")),
        ("def va = '3'\next.va = '1'", None),
        ("ext.va = '3'", Some("1")),
        ("def va = '3'", Some("3")),
    ] {
        let files = gradle(&format!("{first}\n{uses}"), "", "");
        let of = row(&files, A, LEFT);
        assert_eq!(of.as_deref(), want, "{first}");
    }
    let mine = "dependencies { api \"org.ex:left:${rootProject.va}\" }\n";
    let root = "def va = '2'\next { va = '2' }";
    assert_eq!(both(&gradle(root, mine, ""), A), None);
}

/// Groovy ends a line, and a comment on it, at a carriage return alone.
#[test]
fn a_carriage_return_alone_ends_a_line_of_groovy() {
    for (script, want) in [
        ("// c\rext.va = '2'\nUSES", "2"),
        ("ext.vb = '1' // c\rext.va = '2'\nUSES", "2"),
        ("ext.va = '2'\rUSES", "2"),
        ("ext.va =\r'2'\rUSES", "2"),
        ("ext\r.va = '2'\nUSES", "2"),
        ("import java.io.File\rext.va = '2'\rUSES", "2"),
        ("#!x\rext.va = '2'\nUSES", "2"),
        ("/* a\rb */ ext.va = '2'\rUSES", "2"),
        ("dependencies { // c\r api 'org.ex:left:2'\n}\n", "2"),
        (
            "dependencies {\r  // c\r  api('org.ex:right:7')\r  api('org.ex:left:2')\r}\r",
            "2",
        ),
        ("// c\r\next.va = '2'\r\nUSES", "2"),
        // These are no line ends.
        ("// c\u{85}ext.va = '2'\nUSES", "1"),
        ("// c\u{2028}ext.va = '2'\nUSES", "1"),
        ("// c\u{c}ext.va = '2'\nUSES", "1"),
    ] {
        let script = script.replace("USES", USES);
        let of = both(&gradle("", &script, ""), A);
        assert_eq!(of.as_deref(), Some(want), "{script:?}");
    }
    // Every declaration has its row, with the line that git shows.
    let all = "configurations { api }\r// one\rdependencies {\r  api 'org.ex:left:1'\r  // two\r  api 'org.ex:right:2'\r}\n// three\rdependencies { api 'org.ex:mid:3' }\n";
    let out = parse_all(&[(A.to_string(), all.to_string())], &[]);
    let rows = out.dependencies.iter();
    let rows: Vec<_> = rows
        .map(|d| (d.coordinate.name.as_str(), d.provenance.line))
        .collect();
    let want = [
        ("org.ex:left", Some(1)),
        ("org.ex:right", Some(1)),
        ("org.ex:mid", Some(2)),
    ];
    assert_eq!(rows, want);
    // A branch without brackets is still one.
    let gated = format!("if (false)\rext.va = '2'\n{USES}");
    assert_eq!(both(&gradle("", &gated, ""), A), None);
    let long = format!("if (false) {{ }} else\rext.va = '2'\n{USES}");
    assert_eq!(both(&gradle("", &long, ""), A), None);
}

/// Kotlin ends a comment at a line feed only, and so does a catalog.
#[test]
fn a_carriage_return_alone_ends_no_comment_of_kotlin_or_toml() {
    let use_it = "dependencies { api(\"org.ex:left:$x\") }\n";
    let script = format!("val x = \"1\"\n// c\rval x = \"2\"\n{use_it}");
    let files = vec![("build.gradle.kts", script)];
    assert_eq!(both(&files, "build.gradle.kts").as_deref(), Some("1"));
    let toml = "[versions]\nva = \"1\" # x\r\n# c\rva = \"2\"\n[libraries]\nleft = { module = \"org.ex:left\", version.ref = \"va\" }\n";
    let files = vec![
        ("settings.gradle", String::new()),
        ("gradle/libs.versions.toml", toml.to_string()),
        ("build.gradle", "dependencies { api libs.left }\n".into()),
    ];
    assert_eq!(both(&files, "build.gradle").as_deref(), Some("1"));
}

/// `gradle.properties` is read as Java reads it.
#[test]
fn a_property_file_is_read_as_java_reads_it() {
    for (props, want) in [
        ("va=2\n", Some("2")),
        ("va=1\rva=2\r", Some("2")),
        ("# c\rva=2\n", Some("2")),
        ("! c\\\nva=2\n", Some("2")),
        ("va=1\\\r2\n", Some("12")),
        ("va=1\\\n   2\n", Some("12")),
        ("va=1\\\r\n 2\r\n", Some("12")),
        ("va=1\\\n\nvb=2\n", Some("1")),
        ("\\\nva=3\n", Some("3")),
        ("va=\\\n\\\n3\n", Some("3")),
        ("va 3\n", Some("3")),
        ("va:4\n", Some("4")),
        ("va\t=\t8\n", Some("8")),
        ("va=\\u0036\n", Some("6")),
        ("v\\u0061=7\n", Some("7")),
        ("va=1\\.2\n", Some("1.2")),
        ("va\\=x=3\nva=4\n", Some("4")),
        ("va\\ x=2\nva=6\n", Some("6")),
        // What is behind the value is a part of it, so there is no such
        // version.
        ("va=5  \n", None),
        ("va=2 # c\n", None),
        ("va==3\n", None),
        ("va=2\\\\\nvb=3\n", None),
        ("va=1\u{c}va=2\n", None),
        ("va 1=2\n", None),
        ("va=1\\t2\n", None),
        ("va=1\\", Some("1")),
        ("vb=\u{e9}\nva=2\n", Some("2")),
        ("va=1\u{e9}\n", None),
    ] {
        let files = vec![
            ("settings.gradle", String::new()),
            ("gradle.properties", props.to_string()),
            ("build.gradle", USES.to_string()),
        ];
        let of = both(&files, "build.gradle");
        assert_eq!(of.as_deref(), want, "{props:?}");
    }
}

/// So are the options of a Maven build and a lockfile.
#[test]
fn options_and_lockfiles_have_the_lines_of_java() {
    for (config, want) in [
        ("-B\r-Dva=2", "2"),
        ("# c\r-Dva=2\n", "2"),
        ("# c -Dva=2", "1"),
    ] {
        let files = with_config("${va}", config);
        assert_eq!(both(&files, POM).as_deref(), Some(want), "{config:?}");
    }
    let lock = "# c\rorg.ex:left:1=api\rorg.ex:right:2=api\nempty=x\n";
    let owned = [
        ("build.gradle".to_string(), String::new()),
        ("gradle.lockfile".to_string(), lock.to_string()),
    ];
    let out = parse_all(&owned, &[]);
    let rows = out.dependencies.iter();
    let rows: Vec<_> = rows
        .map(|d| {
            (
                d.coordinate.name.as_str(),
                d.locked_version.as_deref(),
                d.provenance.line,
            )
        })
        .collect();
    let want = [
        ("org.ex:left", Some("1"), Some(1)),
        ("org.ex:right", Some("2"), Some(1)),
    ];
    assert_eq!(rows, want);
}

/// A build with the projects `:p`, which gives `va` the value 2, `:q`, which
/// gives it 3, and `:p:c`, whose folder is `x/a` by the statement `moves`.
/// Gradle has 2 for the script there.
fn moved(moves: &str, more: &[(&'static str, &str)]) -> Files<'static> {
    let mut files = vec![
        (
            "settings.gradle",
            format!("include 'p', 'q', 'p:c'\n{moves}\n"),
        ),
        ("build.gradle", String::new()),
        ("p/build.gradle", "ext.va = '2'\n".into()),
        ("q/build.gradle", "ext.va = '3'\n".into()),
        ("x/a/build.gradle", USES.into()),
    ];
    for (path, text) in more {
        files.retain(|(p, _)| p != path);
        files.push((path, (*text).to_string()));
    }
    files
}

const MOVED: &str = "x/a/build.gradle";

/// Whether a file of `files` is noted as not read in full.
fn is_noted(files: &Files<'_>, path: &str) -> bool {
    let all = files.iter().map(|(p, t)| ((*p).to_string(), t.clone()));
    let all: Vec<(String, String)> = all.collect();
    super::tests::notes_of(&all).iter().any(|p| p == path)
}

#[test]
fn a_project_that_settings_move_has_the_values_of_its_parents() {
    for s in [
        "project(':p:c').projectDir = file('x/a')",
        "project(':p:c').projectDir = new File(rootDir, 'x/a')",
        "project(':p:c').projectDir = new File(settingsDir, \"x/a\")",
        "project(':p:c').projectDir = \"$rootDir/x/a\" as File",
        "project(':p:c').setProjectDir(file('x/a'))",
        "project(':p:c').projectDir = file('y')\nproject(':p:c').projectDir = file('x/a')",
        "['a'].each { n -> include \"p:$n\"\nproject(\":p:$n\").projectDir = file(\"x/$n\") }",
        "['a'].each { n -> include \"p:c-$n\"\nproject(\":p:c-${n}\").projectDir = new File(rootDir, \"x/${n}\") }",
    ] {
        let files = moved(s, &[]);
        assert_eq!(both(&files, MOVED).as_deref(), Some("2"), "{s}");
        assert!(!is_noted(&files, "settings.gradle"), "{s}");
    }
    // The script there is that of `:p:c`, or of no project. That a statement
    // need not run is noted.
    for s in [
        "if (true) { project(':p:c').projectDir = file('x/a') }",
        "if (true) project(':p:c').projectDir = file('x/a')",
        "if (hasProperty('q')) { project(':p:c').projectDir = file('y') } else { project(':p:c').projectDir = file('x/a') }",
        "if (false) return\nproject(':p:c').projectDir = file('x/a')",
    ] {
        let files = moved(s, &[]);
        assert_eq!(both(&files, MOVED).as_deref(), Some("2"), "{s}");
        assert!(is_noted(&files, "settings.gradle"), "{s}");
    }
    for s in [
        "project(':p').children.findAll { it.name == 'c' }.each { it.projectDir = file('x/a') }",
        "project(':p').children.each { it.projectDir = new File(rootDir, 'x/a') }",
        "for (n in ['p:c']) { project(\":$n\").projectDir = file('x/a') }",
        "for (n in [':p:c']) project(n).projectDir = file('x/a')",
        "def d = 'x/a'\nproject(':p:c').projectDir = file(d)",
        "def f(n, d) { project(n).projectDir = file(d) }\nf(':p:c', 'x/a')",
        "project(':p:c').projectDir = new File(new File(rootDir, 'x'), 'a')",
        "project(':p:c').projectDir = file(true ? 'x/a' : 'y')",
        "project(':p:c').with { projectDir = file('x/a') }",
        "findProject(':p:c')?.projectDir = file('x/a')",
        "def c = project(':p:c')\nc.projectDir = file('x/a')",
        "gradle.settingsEvaluated { it.project(':p:c').projectDir = file('x/a') }",
        "project(':p:c').setProperty('projectDir', file('x/a'))",
        "project(':p:c').\"${'projectDir'}\" = file('x/a')",
        "for (n in ['c']) { project(\":p:$n\").projectDir = file('x/a') }",
        "['a'].each { n -> project(\":p:c\").projectDir = file(\"x/$n\") }",
    ] {
        let files = moved(s, &[]);
        assert_eq!(both(&files, MOVED), None, "{s}");
        assert!(is_noted(&files, "settings.gradle"), "{s}");
    }
}

/// Of two projects that can have a folder it is not known which one has it.
#[test]
fn a_folder_of_two_projects_has_no_certain_value() {
    for s in [
        "if (true) project(':p:c').projectDir = file('x/a')\nelse project(':q').projectDir = file('x/a')",
        "['a'].each { n -> project(\":p:$n\").projectDir = file(\"x/$n\") }\nif (false) project(':q').projectDir = file('x/a')",
    ] {
        assert_eq!(both(&moved(s, &[]), MOVED), None, "{s}");
    }
}

/// Without the move, an `include` that is computed can name the folder.
#[test]
fn a_move_that_need_not_run_can_leave_a_folder_to_another_project() {
    let by = "if (false) project(':p:c').projectDir = file('x/a')";
    for (more, want) in [
        ("include 'x:b'", Some("2")),
        ("['b'].each { n -> include \"x:b-$n\" }", Some("2")),
        ("['a'].each { n -> include \"x:$n\" }", None),
        ("def n = 'x:a'\ninclude n", None),
        ("include(['x:a'] as String[])", None),
        ("include 'x:a'", None),
    ] {
        let files = moved(
            &format!("{more}\n{by}"),
            &[("x/build.gradle", "ext.va = '4'\n")],
        );
        assert_eq!(both(&files, MOVED).as_deref(), want, "{more}");
    }
}

/// A script that the settings apply, a plugin of the settings and a class
/// can do the same.
#[test]
fn other_code_of_the_settings_can_move_a_project() {
    let by = "project(':p:c').projectDir = new File(rootDir, 'x/a')\n";
    let class = "class P : Plugin<Settings> { override fun apply(s: Settings) { s.project(\":p:c\").projectDir = java.io.File(\"x/a\") } }\n";
    for (s, more) in [
        ("apply from: 'm.gradle'", vec![("m.gradle", by)]),
        (
            "apply from: 'g/m.gradle'",
            vec![
                ("g/m.gradle", "apply from: 'n.gradle'\n"),
                ("g/n.gradle", by),
            ],
        ),
        ("", vec![("buildSrc/src/main/groovy/x.settings.gradle", by)]),
        ("", vec![("buildSrc/src/main/kotlin/P.kt", class)]),
    ] {
        let files = moved(s, &more);
        assert_eq!(both(&files, MOVED), None, "{more:?}");
        assert!(is_noted(&files, "settings.gradle"), "{more:?}");
    }
    // One that nothing of the settings applies moves none.
    let other = [("m.gradle", "task.projectDir = file('x/a')\n")];
    let exact = "project(':p:c').projectDir = file('x/a')";
    assert_eq!(both(&moved(exact, &other), MOVED).as_deref(), Some("2"));
}

/// What no other project can give is certain wherever the project is.
#[test]
fn a_moved_project_keeps_what_only_the_root_and_itself_give() {
    let by_loop = "for (n in [':p:c']) { project(n).projectDir = file('x/a') }";
    let none = [("p/build.gradle", ""), ("q/build.gradle", "")];
    let with = |more: &[(&'static str, &str)]| {
        let mut all = none.to_vec();
        all.extend(more);
        both(&moved(by_loop, &all), MOVED)
    };
    let props = ("gradle.properties", "va=6\n");
    assert_eq!(with(&[props]).as_deref(), Some("6"));
    let root = ("build.gradle", "ext.va = '6'\n");
    assert_eq!(with(&[root]).as_deref(), Some("6"));
    // Each of these can be the parent.
    assert_eq!(with(&[root, ("q/gradle.properties", "va=5\n")]), None);
    assert_eq!(with(&[root, ("q/build.gradle", "ext[k] = '5'\n")]), None);
    let own: [(&str, &str); 2] = [
        ("x/a/gradle.properties", "va=6\n"),
        (
            MOVED,
            "ext.va = '6'\ndependencies { api \"org.ex:left:$va\" }\n",
        ),
    ];
    for one in own {
        let files = moved(by_loop, &[one]);
        assert_eq!(both(&files, MOVED).as_deref(), Some("6"), "{one:?}");
    }
    let all = ("build.gradle", "subprojects { version = '6' }\n");
    let uses = "dependencies { api \"org.ex:left:$version\" }\n";
    let files = moved(by_loop, &[all, (MOVED, uses)]);
    assert_eq!(both(&files, MOVED).as_deref(), Some("6"));
    // A project that was not moved can have a parent that is not known.
    let parent = "for (n in [':p']) { project(n).projectDir = file('y') }";
    let files = moved(parent, &[("p/c/build.gradle", USES)]);
    assert_eq!(both(&files, "p/c/build.gradle"), None);
    // And a use of another project says which one.
    let of = "dependencies { api \"org.ex:left:${project(':q').va}\" }\n";
    let q = "for (n in [':q']) { project(n).projectDir = file('y') }";
    let files = moved(q, &[("p/build.gradle", of)]);
    assert_eq!(both(&files, "p/build.gradle"), None);
}

/// A child is made in the folder that its parent has then.
#[test]
fn the_order_of_the_settings_counts() {
    let y = ("x/build.gradle", "ext.va = '4'\n");
    let to = "project(':p').projectDir = file('x')\n";
    let mut files = moved("", &[y]);
    files[0].1 = format!("include 'p', 'q'\n{to}include 'p:a'\n");
    assert_eq!(both(&files, MOVED).as_deref(), Some("4"));
    let mut files = moved("", &[y, ("p/a/build.gradle", USES)]);
    files[0].1 = format!("include 'p', 'q', 'p:a'\n{to}");
    assert_eq!(both(&files, "p/a/build.gradle").as_deref(), Some("4"));
    assert_eq!(both(&files, MOVED), None);
}

/// A project can be outside of the folder of its settings.
#[test]
fn a_project_of_another_folder_is_of_the_build_that_names_it() {
    let build = |settings: &str, more: &[(&'static str, &str)]| {
        let mut files: Files<'static> = vec![
            ("app/settings.gradle", format!("include 'x'\n{settings}\n")),
            (
                "app/build.gradle",
                "subprojects { dependencies { api 'org.ex:mid:1' } }\n".into(),
            ),
            ("app/x/build.gradle", USES.into()),
            ("app/gradle.properties", "va=2\n".into()),
            ("gradle.properties", "va=1\n".into()),
            ("lib/build.gradle", USES.into()),
        ];
        files.extend(more.iter().map(|(p, t)| (*p, (*t).to_string())));
        files
    };
    let mid = |files: &Files<'_>| {
        let all = files.iter().map(|(p, t)| ((*p).to_string(), t.clone()));
        let out = parse_all(&all.collect::<Vec<_>>(), &[]);
        let mut rows = out.dependencies.iter();
        rows.any(|d| {
            let m = &out.modules[d.module.0 as usize];
            m.path == "lib" && d.coordinate.name == "org.ex:mid"
        })
    };
    const LIB: &str = "lib/build.gradle";
    for s in [
        "include 'lib'\nproject(':lib').projectDir = file('../lib')",
        "include 'lib'\nproject(':lib').projectDir = new File(rootDir, '../lib')",
        "includeFlat 'lib'",
    ] {
        let files = build(s, &[]);
        assert_eq!(both(&files, LIB).as_deref(), Some("2"), "{s}");
        assert!(mid(&files), "{s}");
        // One of two builds: nothing says which is meant.
        let files = build(
            s,
            &[("settings.gradle", "include 'lib'\n"), ("build.gradle", "")],
        );
        assert_eq!(both(&files, LIB), None, "{s}");
        assert!(mid(&files) || is_noted(&files, LIB), "{s}");
    }
    for s in [
        "for (n in ['lib']) { include n; project(\":$n\").projectDir = file(\"../$n\") }",
        "include 'lib'\nif (true) project(':lib').projectDir = new File(rootDir.parentFile, 'lib')",
    ] {
        let files = build(s, &[]);
        assert_eq!(both(&files, LIB), None, "{s}");
        assert!(is_noted(&files, "app/settings.gradle"), "{s}");
        assert!(mid(&files) || is_noted(&files, LIB), "{s}");
    }
    // Settings that move projects below them leave the others alone.
    let files = build(
        "for (n in [':x']) { project(n).projectDir = file('y') }",
        &[],
    );
    assert_eq!(both(&files, LIB).as_deref(), Some("1"));
    // The catalog is that of the build.
    let toml = |v: &str| {
        format!(
            "[versions]\nva = \"{v}\"\n[libraries]\nleft = {{ module = \"org.ex:left\", version.ref = \"va\" }}\n"
        )
    };
    let (one, two) = (toml("1"), toml("2"));
    let mut files = build(
        "includeFlat 'lib'",
        &[
            ("gradle/libs.versions.toml", &one),
            ("app/gradle/libs.versions.toml", &two),
        ],
    );
    files.retain(|(p, _)| *p != LIB);
    files.push((LIB, "dependencies { api libs.left }\n".into()));
    assert_eq!(both(&files, LIB).as_deref(), Some("2"));
}

/// The name of a project that was moved is that of its path.
#[test]
fn a_moved_project_publishes_the_name_of_its_path() {
    let published = |moves: &str| {
        let files = moved(moves, &[(MOVED, "group = 'g'\n")]);
        let all = files.iter().map(|(p, t)| ((*p).to_string(), t.clone()));
        let out = parse_all(&all.collect::<Vec<_>>(), &[]);
        let known = crate::model::computed_name::PREFIX;
        let of = |p: &crate::model::Provenance| p.path == MOVED;
        let unsure = out.diagnostics.iter();
        let unsure = unsure
            .filter(|d| of(&d.provenance))
            .any(|d| d.message.starts_with(known));
        let names = out.publications.iter().map(|p| p.coordinate.name.clone());
        (
            names.collect::<Vec<_>>().contains(&"g:c".to_string()),
            unsure,
        )
    };
    assert_eq!(
        published("project(':p:c').projectDir = file('x/a')"),
        (true, false)
    );
    let by_loop = "for (n in [':p:c']) { project(n).projectDir = file('x/a') }";
    assert!(published(by_loop).1);
}

/// The settings can give a version of a catalog another value, and then every
/// use of that version is uncertain: by a library, by a plugin, and alone.
#[test]
fn a_catalog_version_that_the_settings_change_is_not_certain() {
    let toml = "[versions]\nva = \"1\"\nvb = \"1\"\n[libraries]\nleft = { module = \"org.ex:left\", version.ref = \"va\" }\nright = { module = \"org.ex:right\", version.ref = \"vb\" }\n[plugins]\nkt = { id = \"org.ex.kt\", version.ref = \"va\" }\nku = { id = \"org.ex.ku\", version.ref = \"vb\" }\n[bundles]\nall = [\"left\", \"right\"]\n";
    let script = "plugins {\n  alias(libs.plugins.kt)\n  alias(libs.plugins.ku)\n}\ndependencies {\n  api libs.left\n  api libs.right\n  api \"org.ex:alone:${libs.versions.va.get()}\"\n  api \"org.ex:other:${libs.versions.vb.get()}\"\n}\n";
    let build = |change: &str, script: &str| -> Files<'static> {
        let change = match change {
            "" => String::new(),
            c => format!(
                "dependencyResolutionManagement {{ versionCatalogs {{ libs {{ {c} }} }} }}\n"
            ),
        };
        vec![
            ("settings.gradle", change),
            ("gradle/libs.versions.toml", toml.to_string()),
            ("build.gradle", script.to_string()),
        ]
    };
    const B: &str = "build.gradle";
    let kt = "org.ex.kt:org.ex.kt.gradle.plugin";
    let ku = "org.ex.ku:org.ex.ku.gradle.plugin";
    for (change, want) in [
        ("", Some("1")),
        ("version('va', '2')", None),
        ("version(\"va\", '2')", None),
        ("version('va') { strictly '2' }", None),
        ("version('vc', '2')", Some("1")),
    ] {
        let files = build(change, script);
        for (changed, same) in [
            (LEFT, "org.ex:right"),
            ("org.ex:alone", "org.ex:other"),
            (kt, ku),
        ] {
            assert_eq!(
                row(&files, B, changed).as_deref(),
                want,
                "{changed}: {change}"
            );
            assert_eq!(
                row(&files, B, same).as_deref(),
                Some("1"),
                "{same}: {change}"
            );
        }
        for name in [LEFT, "org.ex:alone"] {
            assert_eq!(fact(&files, B, name).as_deref(), want, "{name}: {change}");
        }
        for name in ["org.ex:right", "org.ex:other"] {
            assert_eq!(
                fact(&files, B, name).as_deref(),
                Some("1"),
                "{name}: {change}"
            );
        }
        let bundle = build(change, "dependencies { api libs.bundles.all }\n");
        assert_eq!(both(&bundle, B).as_deref(), want, "bundle: {change}");
        assert_eq!(
            row(&bundle, B, "org.ex:right").as_deref(),
            Some("1"),
            "bundle: {change}"
        );
    }
}
