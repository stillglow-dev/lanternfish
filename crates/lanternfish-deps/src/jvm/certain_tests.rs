//! What the rows and the build facts say of the same declaration: a version
//! is certain in both or in none. The value that is wanted is the one that
//! Gradle 8.14 and Maven 3.9 have for the build of the case.

use super::tests::parse_all;
use crate::facts::{FactsInput, ModuleFacts, Role, Slot, resolve_corpus, select_all};
use crate::model::SnapshotId;
use crate::parser::{FileKind, Limits, SourceFile};

type Files<'f> = Vec<(&'f str, String)>;

/// The certain version of `name` in the script or POM `path`, by the rows.
fn row(files: &Files<'_>, path: &str, name: &str) -> Option<String> {
    let owned: Vec<(String, String)> = files
        .iter()
        .map(|(p, t)| ((*p).to_string(), t.clone()))
        .collect();
    let out = parse_all(&owned, &[]);
    let dir = crate::parser::dirname(path);
    let mut rows = out.dependencies.iter().filter(|d| {
        let m = out.modules.get(d.module.0 as usize);
        m.is_some_and(|m| m.path == dir) && d.coordinate.name == name
    });
    let row = rows.next().unwrap_or_else(|| panic!("no row: {files:?}"));
    let c = row.constraint.as_ref()?;
    c.parsed.then(|| c.raw.clone())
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
fn fact(files: &Files<'_>, path: &str, name: &str) -> Option<String> {
    let all = facts_of(files);
    let m = all.iter().find(|m| m.manifest_path == path);
    let m = m.expect("the module");
    let mut of = m.facts.iter();
    let f = of.find(|f| f.name == name && f.condition.is_none() && f.role == Role::Direct);
    let v = select_all(&m.sources, f?, Slot::Declared)?.value?;
    Some(v.trim_start_matches(">=").to_string())
}

/// What both say, which must be the same.
fn both(files: &Files<'_>, path: &str) -> Option<String> {
    let (r, f) = (row(files, path, LEFT), fact(files, path, LEFT));
    assert_eq!(r, f, "the row and the fact of {files:?}");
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
        assert_eq!(both(&gradle(s, USES, ""), A), None, "{s}");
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
            None,
        ),
        (
            "api('org.ex:left:9') { version { if (project.hasProperty('q')) { strictly '1' } } }",
            None,
        ),
        (
            "api('org.ex:left:9') { version { strictly '1' } }",
            Some("1"),
        ),
        (
            "api('org.ex:left:9') { it.version { strictly '1' } }",
            Some("1"),
        ),
        (
            "api('org.ex:left:9') { d -> d.version { strictly '1' } }",
            Some("1"),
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
            None,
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
            None,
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
            None,
        ),
        (
            "version=5\n",
            "",
            "version = '3'\nversion = '4'\ndependencies { api \"org.ex:left:$version\" }\n",
            None,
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
            None,
        ),
        (
            "va=1\n",
            "allprojects { version = '6' }",
            "version = '4'\ndependencies { api \"org.ex:left:$version\" }\n",
            None,
        ),
        (
            "va=1\n",
            "subprojects { setVersion('6') }",
            "dependencies { api \"org.ex:left:$version\" }\n",
            None,
        ),
        (
            "version=5\n",
            "subprojects.each { it.setVersion('6') }",
            "dependencies { api \"org.ex:left:$version\" }\n",
            None,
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
            None,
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
            None,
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
            None,
        ),
        (
            "if (project.hasProperty('q')) { def va = '2' }\ndependencies { api \"org.ex:left:$va\" }\n",
            None,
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
            None,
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
        assert_eq!(row(&gradle(&root, "", ""), A, LEFT), None, "{root}");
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
            None,
        ),
        (
            "version=5\n",
            "subprojects.forEach { it.version = \"6\" }",
            "dependencies { api(\"org.ex:left:$version\") }\n",
            None,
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
            None,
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
    assert_eq!(run(&format!("plugins {{ id 'conv' }}\n{USES}")), None);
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
