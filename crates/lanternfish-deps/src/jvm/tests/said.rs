//! What a script says in a way that is not read, or that is too long to be read, is never
//! passed over: the answer is right, or a note says that it is not known.

use super::blocks::{build, read};
use super::holders::names;
use super::*;

const HEAD: &str = "allprojects { apply plugin: 'maven-publish'\n group = 'g'\n version = '1' }\n";
const KOTLIN: &str =
    "allprojects { apply(plugin = \"maven-publish\")\n group = \"g\"\n version = \"1\" }\n";
const PUBLISH: &str = "publishing { publications { m(MavenPublication) { artifactId = 'x' } } }\n";
const KPUBLISH: &str = "configure<PublishingExtension> { publications { create<MavenPublication>(\"m\") { artifactId = \"x\" } } }\n";

/// Whether the names of `:a` are said to be the one that Gradle has, `want`, or not known.
fn is_honest(files: &[(String, String)], want: &str) -> Result<bool, String> {
    let got = names(files);
    let of = |s: &str| {
        let own = got.split(' ').filter_map(|x| x.strip_prefix("a"));
        own.filter_map(|x| x.strip_prefix(s))
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let out = read(files);
    let noted = out.diagnostics.iter().any(|d| {
        let own = d.provenance.path.starts_with("a/build.gradle");
        own && d.message.starts_with("version of ")
            // A script that is applied is not read, in whatever script that is said.
            || d.message == crate::model::not_in_full::APPLIED
    });
    let (said, open) = (of("="), !of("~").is_empty() || !of("?").is_empty() || noted);
    match said.iter().any(|n| n == want) && !open && said.len() == 1 {
        true => Ok(true),
        false if open => Ok(false),
        false => Err(got),
    }
}

/// Each script of the root project, and what `:a` publishes then. `known`: for each `1` when
/// the answer is more than that it is not known.
fn check(kotlin: bool, known: &str, cases: &[(String, &str)]) {
    let (head, own) = if kotlin {
        (KOTLIN, KPUBLISH)
    } else {
        (HEAD, PUBLISH)
    };
    let (mut wrong, mut right) = (Vec::new(), String::new());
    for (root, want) in cases {
        let files = build(kotlin, "", &format!("{head}{root}\n"), own);
        match is_honest(&files, want) {
            Ok(known) => right.push(if known { '1' } else { '0' }),
            Err(got) => {
                let start: String = root.chars().take(200).collect();
                wrong.push(format!("{start}:\n  {got}\n  not {want}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert_eq!(right, known);
}

/// The projects `:a`, and `n` others.
fn many(n: usize, sep: &str) -> String {
    let others = (0..n).map(|_| "project(':b')".to_string());
    let all: Vec<String> = others.chain(["project(':a')".to_string()]).collect();
    all.join(sep)
}

#[test]
fn a_list_of_many_projects_is_read_or_said() {
    let mut groovy = Vec::new();
    let mut kotlin = Vec::new();
    for n in [3, 40, 70, 140, 300] {
        let all = many(n, ", ");
        for form in [
            "configure([ALL]) { version = '7' }",
            "configure([ALL], { version = '7' })",
            "[ALL].each { p -> p.version = '7' }",
            "[ALL].each { it.version = '7' }",
            "for (p in [ALL]) { p.version = '7' }",
            "for (org.gradle.api.Project p : [ALL]) { p.version = '7' }",
            "def some = [ALL]\nsome.each { p -> p.version = '7' }",
            "def some = [ALL]\nconfigure(some) { version = '7' }",
            "[ALL].each { p -> p.with { version = '7' } }",
            "[ALL]*.version = '7'",
        ] {
            groovy.push((form.replace("ALL", &all), "g:x@7"));
        }
        let sum = many(n, " + ").replace("project(", "subprojects - project(':z') - project(");
        let _ = sum;
        let all = all.replace('\'', "\"");
        for form in [
            "configure(listOf(ALL)) { version = \"7\" }",
            "listOf(ALL).forEach { p -> p.version = \"7\" }",
            "listOf(ALL).forEach { it.version = \"7\" }",
            "for (p in listOf(ALL)) { p.version = \"7\" }",
            "for (p: Project in listOf(ALL)) { p.version = \"7\" }",
            "val some = listOf(ALL)\nsome.forEach { p -> p.version = \"7\" }",
            "val some = listOf(ALL)\nconfigure(some) { version = \"7\" }",
            "listOf(ALL).forEach { p -> p.run { version = \"7\" } }",
        ] {
            kotlin.push((form.replace("ALL", &all), "g:x@7"));
        }
    }
    check(
        false,
        "11111111110000000000000000000000000000000000000000",
        &groovy,
    );
    check(true, "1111111100000000000000000000000000000000", &kotlin);
}

#[test]
fn a_long_way_to_a_project_is_read_or_said() {
    let long = |n: usize| ".project".repeat(n);
    let mut groovy = Vec::new();
    let mut kotlin = Vec::new();
    for n in [1, 5, 30, 300] {
        let of = format!("project(':a'){}", long(n));
        groovy.push((format!("{of}.version = '7'"), "g:x@7"));
        groovy.push((format!("{of}.with {{ version = '7' }}"), "g:x@7"));
        groovy.push((format!("with({of}) {{ version = '7' }}"), "g:x@7"));
        groovy.push((format!("configure({of}) {{ version = '7' }}"), "g:x@7"));
        groovy.push((format!("def p = {of}\np.version = '7'"), "g:x@7"));
        let of = of.replace('\'', "\"");
        kotlin.push((format!("{of}.version = \"7\""), "g:x@7"));
        kotlin.push((format!("{of}.run {{ version = \"7\" }}"), "g:x@7"));
        kotlin.push((format!("with({of}) {{ version = \"7\" }}"), "g:x@7"));
    }
    check(false, "00000000000000000000", &groovy);
    check(true, "000000000000", &kotlin);
}

/// A loop over the children by their names, a parameter with a long type.
#[test]
fn a_parameter_in_any_form_is_a_project() {
    let typed = "org.gradle.api.Project";
    check(
        false,
        "0001100000000",
        &[
            (
                "childProjects.each { k, p -> p.version = '7' }".into(),
                "g:x@7",
            ),
            (
                "childProjects.values().each { p -> p.version = '7' }".into(),
                "g:x@7",
            ),
            (
                "subprojects.eachWithIndex { p, i -> p.version = '7' }".into(),
                "g:x@7",
            ),
            ("subprojects.each { p -> p.version = '7' }".into(), "g:x@7"),
            (
                format!("subprojects.each {{ {typed} p -> p.version = '7' }}"),
                "g:x@7",
            ),
            (
                format!(
                    "def f = {{ String s, java.util.Map<String, java.util.List<String>> m, {typed} p -> p.version = '7' }}\nsubprojects.each {{ f('', [:], it) }}"
                ),
                "g:x@7",
            ),
            (
                format!("void f({typed} p) {{ p.version = '7' }}\nsubprojects.each {{ f(it) }}"),
                "g:x@7",
            ),
            ("def f = { version = '7' }\nsubprojects(f)".into(), "g:x@7"),
            (
                "def f = { version = '7' }\nconfigure(subprojects, f)".into(),
                "g:x@7",
            ),
            (
                "def f = { version = '7' }\nproject(':a', f)".into(),
                "g:x@7",
            ),
            (
                "def f = { it.version = '7' }\nsubprojects.each(f)".into(),
                "g:x@7",
            ),
            (
                "def f(p) { p.version = '7' }\nsubprojects.each(this.&f)".into(),
                "g:x@7",
            ),
            (
                "def f = { version = '7' }\nsubprojects.each { it.with(f) }".into(),
                "g:x@7",
            ),
        ],
    );
    check(
        true,
        "000001000000",
        &[
            ("for ((k, p) in childProjects) { p.version = \"7\" }".into(), "g:x@7"),
            ("childProjects.forEach { (k, p) -> p.version = \"7\" }".into(), "g:x@7"),
            ("childProjects.forEach { k, p -> p.version = \"7\" }".into(), "g:x@7"),
            ("childProjects.values.forEach { p -> p.version = \"7\" }".into(), "g:x@7"),
            ("subprojects.forEachIndexed { i, p -> p.version = \"7\" }".into(), "g:x@7"),
            (format!("subprojects.forEach {{ p: {typed} -> p.version = \"7\" }}"), "g:x@7"),
            ("val f = { p: Project, s: Map<String, List<Map<String, Map<String, String>>>> -> p.version = \"7\" }\nsubprojects.forEach { f(it, mapOf()) }".into(), "g:x@7"),
            ("fun Project.f() { version = \"7\" }\nsubprojects.forEach { it.f() }".into(), "g:x@7"),
            ("fun f(p: Project): Map<String, List<Map<String, Map<String, Map<String, String>>>>> { p.version = \"7\"; return mapOf() }\nsubprojects.forEach { f(it) }".into(), "g:x@7"),
            ("val f: Project.() -> Unit = { version = \"7\" }\nsubprojects(f)".into(), "g:x@7"),
            ("val f = Action<Project> { version = \"7\" }\nsubprojects(f)".into(), "g:x@7"),
            ("fun f(p: Project) { p.version = \"7\" }\nsubprojects.forEach(::f)".into(), "g:x@7"),
        ],
    );
}

/// The same for the script of `:a` itself.
fn check_own(kotlin: bool, known: &str, cases: &[(String, &str)]) {
    let head = if kotlin { KOTLIN } else { HEAD };
    let (mut wrong, mut right) = (Vec::new(), String::new());
    for (own, want) in cases {
        let files = build(kotlin, "", head, own);
        match is_honest(&files, want) {
            Ok(known) => right.push(if known { '1' } else { '0' }),
            Err(got) => {
                let start: String = own.chars().take(300).collect();
                wrong.push(format!("{start}:\n  {got}\n  not {want}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert_eq!(right, known);
}

/// Something that is handed to a function of the publications, and functions of them that
/// are not known.
#[test]
fn what_is_handed_to_publications_is_read_or_said() {
    let m = "m(MavenPublication) { artifactId = 'x' }";
    let one = format!("publishing.publications {{ {m} }}\n");
    let ways = |ways: &[&str], start: &str, want: &'static str| -> Vec<(String, &'static str)> {
        ways.iter().map(|w| (format!("{start}{w}"), want)).collect()
    };
    let conf = "def conf = { artifactId = 'z' }\n";
    let mut all = ways(
        &[
            "publishing.publications.all(conf)",
            "publishing.publications.all conf",
            "publishing.publications.configureEach(conf)",
            "publishing.publications.withType(MavenPublication, conf)",
            "publishing.publications.withType(MavenPublication).all(conf)",
            "publishing.publications.withType(MavenPublication).configureEach conf",
            "publishing { publications { all(conf) } }",
            "publishing { publications { withType(MavenPublication, conf) } }",
            "publishing { publications { named('m', conf) } }",
            "publishing.publications.m(conf)",
            "publishing.publications.getByName('m', conf)",
            "publishing.publications.withType(MavenPublication).each(conf)",
        ],
        &format!("{one}{conf}"),
        "g:z@1",
    );
    all.extend(ways(
        &[
            "publishing.publications.all({ artifactId = 'z' })",
            "publishing.publications.withType(MavenPublication, { artifactId = 'z' })",
            "publishing.publications.withType(MavenPublication).all({ artifactId = 'z' })",
            "publishing.publications.withType(MavenPublication).first().with { artifactId = 'z' }",
            "publishing.publications.withType(MavenPublication).toList()[0].artifactId = 'z'",
            "publishing.publications.withType(MavenPublication).find { it.name == 'm' }.artifactId = 'z'",
            "publishing.publications.withType(MavenPublication).find { it.name == 'm' }.with { artifactId = 'z' }",
            "publishing.publications.findAll { it.name == 'm' }.each { it.artifactId = 'z' }",
            "(publishing.publications.m as MavenPublication).artifactId = 'z'",
            "((MavenPublication) publishing.publications.m).artifactId = 'z'",
            "publishing.publications['m'].artifactId = 'z'",
            "publishing.publications.getByName('m').artifactId = 'z'",
            "publishing.publications.m.artifactId = 'z'",
            "publishing { publications { m.artifactId = 'z' } }",
            "publishing { publications.m { artifactId = 'z' } }",
            "def p = publishing.publications.m\np.artifactId = 'z'",
            "def p = publishing.publications\np.m.artifactId = 'z'",
            "def p = publishing.publications\np.all { artifactId = 'z' }",
            "def e = publishing\ne.publications.all { artifactId = 'z' }",
            "def e = extensions.getByType(PublishingExtension)\ne.publications.all { artifactId = 'z' }",
            "def f(p) { p.artifactId = 'z' }\nf(publishing.publications.m)",
            "def f(p) { p.artifactId = 'z' }\npublishing.publications.all { f(it) }",
            "def f(p) { p.artifactId = 'z' }\npublishing.publications.all { f(delegate) }",
        ],
        &one,
        "g:z@1",
    ));
    all.extend(ways(
        &[
            "publishing.publications.create('m', MavenPublication, { artifactId = 'z' })",
            "publishing.publications.create('m', MavenPublication, conf)",
            "publishing.publications.m(MavenPublication, conf)",
            "publishing { publications { m(MavenPublication, conf) } }",
            "publishing { publications { m(MavenPublication, { artifactId = 'z' }) } }",
            "publishing.publications({ m(MavenPublication) { artifactId = 'z' } })",
            "publishing({ publications { m(MavenPublication) { artifactId = 'z' } } })",
            "def all = { m(MavenPublication) { artifactId = 'z' } }\npublishing.publications(all)",
            "def all = { publications { m(MavenPublication) { artifactId = 'z' } } }\npublishing(all)",
            "def make(c) { c.create('m', MavenPublication) { artifactId = 'z' } }\nmake(publishing.publications)",
            "def make(e) { e.publications.create('m', MavenPublication) { artifactId = 'z' } }\nmake(publishing)",
            "def t = MavenPublication\npublishing.publications.create('m', t) { artifactId = 'z' }",
            "def t = MavenPublication\npublishing.publications.create('m', t).artifactId = 'z'",
            "publishing.publications.with { create('m', MavenPublication) { artifactId = 'z' } }",
            "publishing.with { publications.create('m', MavenPublication) { artifactId = 'z' } }",
            "project.publishing.publications.create('m', org.gradle.api.publish.maven.MavenPublication) { artifactId = 'z' }",
            "['m'].each { n -> publishing.publications.create(n, MavenPublication) { artifactId = 'z' } }",
            "['m'].each { n -> publishing.publications { \"$n\"(MavenPublication) { artifactId = 'z' } } }",
            "publishing.publications.create('m', MavenPublication).with { artifactId = 'z' }",
            "publishing.publications.create(name: 'm', type: MavenPublication) { artifactId = 'z' }",
        ],
        conf,
        "g:z@1",
    ));
    check_own(
        false,
        "0000000000000000000000111110000000000000000000000000000",
        &all,
    );
    let one = "configure<PublishingExtension> { publications { create<MavenPublication>(\"m\") { artifactId = \"x\" } } }\n";
    let conf = "val conf: MavenPublication.() -> Unit = { artifactId = \"z\" }\n";
    let e = "extensions.getByType<PublishingExtension>()";
    let mut all: Vec<(String, &str)> = [
        "E.publications.withType<MavenPublication>().all(conf)",
        "E.publications.withType<MavenPublication>(conf)",
        "E.publications.withType(MavenPublication::class.java, conf)",
        "E.publications.withType<MavenPublication>().configureEach(conf)",
        "E.publications.named<MavenPublication>(\"m\", conf)",
        "E.publications { withType<MavenPublication>().all(conf) }",
        "E.publications { named<MavenPublication>(\"m\", conf) }",
        "E.publications.withType<MavenPublication>().forEach(conf)",
        "E.publications.withType<MavenPublication>().forEach { conf(it) }",
        "E.publications.withType<MavenPublication>().first().apply { artifactId = \"z\" }",
        "E.publications.withType<MavenPublication>().single().artifactId = \"z\"",
        "(E.publications[\"m\"] as MavenPublication).artifactId = \"z\"",
        "(E.publications[\"m\"] as MavenPublication).apply { artifactId = \"z\" }",
        "(E.publications[\"m\"] as MavenPublication).run { artifactId = \"z\" }",
        "with(E.publications[\"m\"] as MavenPublication) { artifactId = \"z\" }",
        "val p = E.publications[\"m\"] as MavenPublication\np.artifactId = \"z\"",
        "val p by E.publications.existing(MavenPublication::class) { artifactId = \"z\" }",
        "val m by E.publications.getting(MavenPublication::class) { artifactId = \"z\" }",
        "E.publications.filterIsInstance<MavenPublication>().forEach { it.artifactId = \"z\" }",
        "E.publications.all { if (this is MavenPublication) artifactId = \"z\" }",
        "E.publications.all { (this as MavenPublication).artifactId = \"z\" }",
        "for (p in E.publications) { if (p is MavenPublication) p.artifactId = \"z\" }",
        "for (p in E.publications.withType<MavenPublication>()) { p.artifactId = \"z\" }",
        "fun MavenPublication.f() { artifactId = \"z\" }\nE.publications.withType<MavenPublication>().all { f() }",
        "fun f(p: MavenPublication) { p.artifactId = \"z\" }\nE.publications.withType<MavenPublication>().all { f(this) }",
        "fun f(p: MavenPublication) { p.artifactId = \"z\" }\nE.publications.withType<MavenPublication>().forEach(::f)",
    ]
    .iter()
    .map(|w| (format!("{one}{conf}{}", w.replace("E.", &format!("{e}."))), "g:z@1"))
    .collect();
    let makes = [
        "E.publications.create<MavenPublication>(\"m\", conf)",
        "E.publications.create(\"m\", MavenPublication::class.java, conf)",
        "E.publications.create(\"m\", MavenPublication::class, conf)",
        "E.publications.create(\"m\", MavenPublication::class.java).conf()",
        "E.publications.create<MavenPublication>(\"m\").apply(conf)",
        "E.publications.register<MavenPublication>(\"m\", conf)",
        "E.publications { create<MavenPublication>(\"m\", conf) }",
        "E.publications.run { create<MavenPublication>(\"m\") { artifactId = \"z\" } }",
        "E.publications.let { it.create<MavenPublication>(\"m\") { artifactId = \"z\" } }",
        "E.publications.let { c -> c.create<MavenPublication>(\"m\") { artifactId = \"z\" } }",
        "E.run { publications.create<MavenPublication>(\"m\") { artifactId = \"z\" } }",
        "val c = E.publications\nc.create<MavenPublication>(\"m\") { artifactId = \"z\" }",
        "val e = E.apply { }\ne.publications.create<MavenPublication>(\"m\") { artifactId = \"z\" }",
        "fun PublicationContainer.make() { create<MavenPublication>(\"m\") { artifactId = \"z\" } }\nE.publications.make()",
        "fun PublicationContainer.make() { create<MavenPublication>(\"m\") { artifactId = \"z\" } }\nE.publications { make() }",
        "fun make(c: PublicationContainer) { c.create<MavenPublication>(\"m\") { artifactId = \"z\" } }\nmake(E.publications)",
        "fun PublishingExtension.make() { publications { create<MavenPublication>(\"m\") { artifactId = \"z\" } } }\nE.make()",
        "listOf(\"m\").forEach { n -> E.publications.create<MavenPublication>(n) { artifactId = \"z\" } }",
        "val m by E.publications.creating(MavenPublication::class) { artifactId = \"z\" }",
        "val m by E.publications.registering(MavenPublication::class) { artifactId = \"z\" }",
        "with(E.publications) { create<MavenPublication>(\"m\") { artifactId = \"z\" } }",
        "with(E) { publications { create<MavenPublication>(\"m\") { artifactId = \"z\" } } }",
    ];
    all.extend(makes.iter().map(|w| {
        let own = w
            .replace("E.", &format!("{e}."))
            .replace("(E)", &format!("({e})"));
        (format!("{conf}{own}"), "g:z@1")
    }));
    check_own(
        true,
        "000000000000000000000000000000000000000000000000",
        &all,
    );
}

/// The name of the archives in every form that gives it, and in the order of the scripts.
#[test]
fn the_name_of_the_archives_is_read_or_said() {
    let after = "publishing { publications { m(MavenPublication) { artifactId = BY } } }\n";
    let mut all = Vec::new();
    for (way, want) in [
        ("archivesBaseName = 'z'", "g:z@1"),
        ("archivesBaseName += 'z'", "g:az@1"),
        ("project.archivesBaseName = 'z'", "g:z@1"),
        ("setArchivesBaseName('z')", "g:z@1"),
        ("setProperty('archivesBaseName', 'z')", "g:z@1"),
        ("project['archivesBaseName'] = 'z'", "g:z@1"),
        ("archivesBaseName = 'y'\narchivesBaseName = 'z'", "g:z@1"),
        ("def f() { archivesBaseName = 'z' }\nf()", "g:z@1"),
        ("base { archivesName = 'z' }", "g:z@1"),
        ("base { archivesName.set('z') }", "g:z@1"),
        ("base { archivesName.convention('z') }", "g:z@1"),
        ("base.archivesName.value('z')", "g:z@1"),
        ("base.archivesName = 'z'", "g:z@1"),
    ] {
        for by in ["archivesBaseName", "base.archivesName.get()"] {
            let own = format!("apply plugin: 'java'\n{way}\n{}", after.replace("BY", by));
            all.push((own, want));
        }
    }
    let late = |s: &str| format!("apply plugin: 'java'\n{s}");
    let by = after.replace("BY", "archivesBaseName");
    all.push((late(&format!("{by}archivesBaseName = 'z'")), "g:a@1"));
    all.push((
        late(&format!("afterEvaluate {{ archivesBaseName = 'z' }}\n{by}")),
        "g:a@1",
    ));
    all.push((
        late(&format!(
            "archivesBaseName = 'y'\nafterEvaluate {{ archivesBaseName = 'z' }}\n{by}"
        )),
        "g:y@1",
    ));
    check_own(false, "01000111000001011111000011000", &all);
}

/// What a plugin that a script applies by a name which is not read can do.
#[test]
fn a_plugin_by_a_name_that_is_not_read_can_be_any_of_the_build() {
    let conv = "group = 'k'\nversion = '7'\n";
    let kts = "group = \"k\"\nversion = \"7\"\n";
    for (kotlin, path, text, applies) in [
        (
            false,
            "conv.gradle",
            conv,
            "def n = 'co'\napply plugin: \"${n}nv\"",
        ),
        (
            false,
            "conv.gradle",
            conv,
            "def n = 'co'\napply plugin: n + 'nv'",
        ),
        (
            false,
            "conv.gradle",
            conv,
            "pluginManager.apply(['conv'][0])",
        ),
        (
            false,
            "conv.gradle",
            conv,
            "['conv'].each { apply plugin: it }",
        ),
        (
            false,
            "conv.gradle",
            conv,
            "['conv'].each { id -> pluginManager.apply(id) }",
        ),
        (false, "conv.gradle", conv, "apply plugin: ConvPlugin"),
        (
            true,
            "conv.gradle.kts",
            kts,
            "listOf(\"conv\").forEach { apply(plugin = it) }",
        ),
        (
            true,
            "conv.gradle.kts",
            kts,
            "val n = \"co\"\npluginManager.apply(n + \"nv\")",
        ),
        (true, "conv.gradle.kts", kts, "apply<ConvPlugin>()"),
    ] {
        let (head, publish) = if kotlin {
            (KOTLIN, KPUBLISH)
        } else {
            (HEAD, PUBLISH)
        };
        let mut files = build(kotlin, "", head, &format!("{applies}\n{publish}"));
        let lang = if kotlin { "kotlin" } else { "groovy" };
        files.push((format!("buildSrc/src/main/{lang}/{path}"), text.into()));
        assert!(
            is_honest(&files, "k:x@7").is_ok(),
            "{applies}: {}",
            names(&files)
        );
    }
}

/// A plugin that is registered for another project than that of the script.
#[test]
fn a_plugin_of_another_project_is_its_own() {
    let p = "gradlePlugin { plugins { x { id = 'k.x'\n implementationClass = 'X' } } }";
    for root in [
        format!("project(':a') {{ {p} }}"),
        format!("project(':a').{p}"),
        "project(':a').extensions.configure(GradlePluginDevelopmentExtension) { plugins { x { id = 'k.x'\n implementationClass = 'X' } } }".to_string(),
        "project(':a').gradlePlugin.plugins { x { id = 'k.x'\n implementationClass = 'X' } }".to_string(),
        "subprojects.each { p -> if (p.name == 'a') { p.gradlePlugin { plugins { x { id = 'k.x'\n implementationClass = 'X' } } } } }".to_string(),
        "project(':a').with { gradlePlugin { plugins { x { id = 'k.x'\n implementationClass = 'X' } } } }".to_string(),
    ] {
        let head = format!("{HEAD}subprojects {{ apply plugin: 'java-gradle-plugin' }}\n{root}\n");
        let files = build(false, "", &head, "");
        let got = names(&files);
        let has = got.split(' ').any(|x| x == "a=k.x:k.x.gradle.plugin@1");
        let open = got.split(' ').any(|x| x.starts_with("a~") || x == "a?");
        assert!(has || open, "{root}: {got}");
        let root = got.split(' ').any(|x| x.starts_with(".=k.x"));
        assert!(!root, "{got}");
    }
}

/// So many projects without a script that they are not all looked at are said, and those
/// with one do not count.
#[test]
fn more_projects_without_a_script_than_are_looked_at_are_said() {
    let most = super::super::gradle::MAX_BARE;
    let run_of = |bare: usize, with: usize| {
        let mut include: String = (0..with).map(|i| format!("include 'a{i:05}'\n")).collect();
        include.extend((0..bare).map(|i| format!("include 'b{i:05}'\n")));
        let mut files = vec![
            (
                "settings.gradle".to_string(),
                format!("rootProject.name = 'r'\n{include}"),
            ),
            (
                "build.gradle".to_string(),
                format!(
                    "{HEAD}subprojects {{ if (name == 'b{:05}') {{ publishing {{ publications {{ m(MavenPublication) {{ }} }} }} }} }}\n",
                    bare - 1
                ),
            ),
        ];
        files.extend((0..with).map(|i| (format!("a{i:05}/build.gradle"), String::new())));
        read(&files)
    };
    let last = |n: usize| format!("g:b{:05}", n - 1);
    let out = run_of(10, most);
    let has = |out: &ParseOutput, n: usize| {
        out.publications
            .iter()
            .any(|p| p.coordinate.name == last(n))
    };
    assert!(has(&out, 10), "{:?}", out.publications.len());
    let out = run_of(most + 5, 0);
    let said = |out: &ParseOutput| {
        out.diagnostics
            .iter()
            .any(|d| d.message.contains("without a script; the rest"))
    };
    assert!(!has(&out, most + 5) && said(&out));
    let out = run_of(most, 0);
    assert!(has(&out, most) && !said(&out));
}

/// More variables, conditions and statements than are kept of one script.
#[test]
fn more_of_a_kind_than_is_kept_is_said() {
    let mut all = Vec::new();
    for n in [10, 70, 300] {
        let locals: String = (0..n)
            .map(|i| format!("def f{i}(x) {{ def group = 'q'\n def z = 1 }}\n"))
            .collect();
        all.push((
            format!("{locals}{PUBLISH}afterEvaluate {{ def version = '3'\n version = '4' }}\n"),
            "g:x@1",
        ));
        let ifs: String = (0..n)
            .map(|i| format!("if (name == 'q{i}') {{ version = '{i}' }}\n"))
            .collect();
        all.push((
            format!("{ifs}{PUBLISH}if (name == 'a') {{ version = '7' }}\n"),
            "g:x@7",
        ));
        all.push((
            format!("{ifs}{PUBLISH}if (name == 'b') {{ version = '7' }}\n"),
            "g:x@1",
        ));
        let sets: String = (0..n).map(|i| format!("version = '{i}'\n")).collect();
        all.push((format!("{sets}{PUBLISH}version = '7'\n"), "g:x@7"));
        let applies: String = (0..n)
            .map(|i| format!("apply plugin: 'java'\next.a{i} = 1\n"))
            .collect();
        all.push((format!("{applies}{PUBLISH}version = '7'\n"), "g:x@7"));
        let nested = "if (true) { ".repeat(n);
        let close = "}\n".repeat(n);
        all.push((format!("{PUBLISH}{nested} version = '7'\n{close}"), "g:x@7"));
        let cases: String = (0..n)
            .map(|i| format!("case 'q{i}': version = '3'; break\n"))
            .collect();
        all.push((
            format!("{PUBLISH}switch (name) {{\n{cases}case 'a': version = '7'; break\n}}\n"),
            "g:x@7",
        ));
        let each: String = (0..n)
            .map(|i| {
                format!(
                    "publishing.publications.withType(MavenPublication) {{ groupId = 'h{i}' }}\n"
                )
            })
            .collect();
        all.push((
            format!("{PUBLISH}{each}"),
            if n == 10 {
                "h9:x@1"
            } else if n == 70 {
                "h69:x@1"
            } else {
                "h299:x@1"
            },
        ));
    }
    check_own(false, "111111011110110010001000", &all);
}

/// Scripts and plugins that apply each other in a long row.
#[test]
fn a_long_row_of_scripts_is_followed_or_said() {
    for n in [3, 8, 12, 40] {
        let mut files = build(
            false,
            "",
            HEAD,
            &format!("apply from: rootProject.file('s0.gradle')\n{PUBLISH}"),
        );
        let mut by_plugin = build(false, "", HEAD, &format!("apply plugin: 'c0'\n{PUBLISH}"));
        let mut makes = build(false, "", HEAD, "apply plugin: 'c0'\n");
        for i in 0..n {
            let last = i + 1 == n;
            let next = if last {
                "version = '7'\n".into()
            } else {
                format!("apply from: rootProject.file('s{}.gradle')\n", i + 1)
            };
            files.push((format!("s{i}.gradle"), next));
            let next = if last {
                "version = '7'\n".into()
            } else {
                format!("apply plugin: 'c{}'\n", i + 1)
            };
            let path = format!("buildSrc/src/main/groovy/c{i}.gradle");
            let next_makes = if last {
                format!("version = '7'\n{PUBLISH}")
            } else {
                next.clone()
            };
            by_plugin.push((path.clone(), next));
            makes.push((path, next_makes));
        }
        for files in [files, by_plugin, makes] {
            assert!(is_honest(&files, "g:x@7").is_ok(), "{n}: {}", names(&files));
        }
    }
}

/// Every way to give a project a version that a script of the root project has.
#[test]
fn a_version_given_in_any_way_is_read_or_said() {
    let groovy = [
        "project(':a').version = '7'",
        "project(':a').tap { version = '7' }",
        "project(':a').with { it.version = '7' }",
        "project(':a').with { p -> p.version = '7' }",
        "project(':a').each { it.version = '7' }",
        "project(':a').identity { version = '7' }",
        "project(':a').configure(project(':a')) { version = '7' }",
        "project(':a').allprojects { version = '7' }",
        "project(':a') { p -> p.version = '7' }",
        "project(':a') { project.version = '7' }",
        "project(':a') { project -> project.version = '7' }",
        "project(':a') { allprojects { version = '7' } }",
        "project(':a') { ext { }\n version '7' }",
        "project(':a') { version('7') }",
        "project(':a') { it.version('7') }",
        "project(':a') { setProperty 'version', '7' }",
        "project(':a') { setVersion '7' }",
        "project(':a').setVersion '7'",
        "project(':a').'version' = '7'",
        "project(':a')['version'] = '7'",
        "project(':a').\"${'ver' + 'sion'}\" = '7'",
        "project(':a').setProperty(\"${'ver' + 'sion'}\", '7')",
        "[version: '7'].each { k, v -> project(':a')[k] = v }",
        "[version: '7'].each { k, v -> project(':a').setProperty(k, v) }",
        "[version: '7'].each { k, v -> project(':a').\"$k\" = v }",
        "project(':a').with { x -> x.with { y -> y.version = '7' } }",
        "getProject().project(':a').version = '7'",
        "this.project(':a').version = '7'",
        "rootProject.project(':a').version = '7'",
        "gradle.rootProject.project(':a').version = '7'",
        "project.getRootProject().project(':a').version = '7'",
        "findProject(':a').version = '7'",
        "findProject(':a')?.version = '7'",
        "project.findProject(':a')?.with { version = '7' }",
        "childProjects['a'].version = '7'",
        "childProjects.a.version = '7'",
        "childProjects.get('a').version = '7'",
        "getChildProjects().a.version = '7'",
        "subprojects.find { it.name == 'a' }.version = '7'",
        "subprojects.find { it.name == 'a' }.with { version = '7' }",
        "subprojects.findAll { it.name == 'a' }.each { version = '7'; it.version = '7' }",
        "subprojects.findAll { it.name == 'a' }*.version = '7'",
        "subprojects.findAll { it.name == 'a' }*.setVersion('7')",
        "subprojects.toList().first().version = '7'",
        "subprojects[0].version = '7'",
        "subprojects.first().version = '7'",
        "subprojects.iterator().next().version = '7'",
        "subprojects.stream().filter { it.name == 'a' }.forEach { it.version = '7' }",
        "subprojects.stream().forEach { it.version = '7' }",
        "subprojects.sort { it.name }.each { it.version = '7' }",
        "subprojects.collect { it }.each { it.version = '7' }",
        "subprojects.any { it.version = '7'; false }",
        "subprojects.every { it.version = '7'; true }",
        "subprojects.inject(0) { n, p -> p.version = '7'; n }",
        "getSubprojects().each { it.version = '7' }",
        "project.subprojects { version = '7' }",
        "subprojects { sub -> sub.version = '7' }",
        "subprojects { sub -> version = '7' }",
        "subprojects() { version = '7' }",
        "subprojects({ version = '7' })",
        "subprojects { delegate.version = '7' }",
        "subprojects { this.project(':a').version = '7' }",
        "subprojects { owner.project(':a').version = '7' }",
        "subprojects { rootProject.project(':a').version = '7' }",
        "subprojects { rootProject.subprojects.each { it.version = '7' } }",
        "subprojects { parent.childProjects.each { k, v -> v.version = '7' } }",
        "allprojects.each { if (it != rootProject) it.version = '7' }",
        "(allprojects - rootProject).each { it.version = '7' }",
        "(subprojects - project(':b')).each { it.version = '7' }",
        "configure(allprojects - rootProject) { version = '7' }",
        "configure(allprojects.findAll { it.path != ':' }) { version = '7' }",
        "configure([project(':a')] as Set) { version = '7' }",
        "configure(['a', 'b'].collect { project(\":$it\") }) { version = '7' }",
        "['a', 'b'].each { project(\":$it\").version = '7' }",
        "['a', 'b'].each { project(\":$it\") { version = '7' } }",
        "['a', 'b'].each { n -> project(':' + n) { version = '7' } }",
        "for (n in ['a', 'b']) { project(\":$n\").version = '7' }",
        "for (n in ['a', 'b']) project(\":$n\").version = '7'",
        "for (p in subprojects) p.version = '7'",
        "for (int i = 0; i < 2; i++) { subprojects[i].version = '7' }",
        "def i = 0\nwhile (i < 1) { project(':a').version = '7'; i++ }",
        "def i = 0\ndo { project(':a').version = '7' } while (i > 1)",
        "switch (1) { case 1: project(':a').version = '7' }",
        "try { project(':a').version = '7' } finally { }",
        "try { throw new Exception() } catch (e) { project(':a').version = '7' }",
        "def a = project(':a')\na.version = '7'",
        "def a = project(':a')\na.with { version = '7' }",
        "def a = project(':a'), b = project(':b')\nb.version = '3'\na.version = '7'",
        "def (a, b) = [project(':a'), project(':b')]\na.version = '7'",
        "def m = [x: project(':a')]\nm.x.version = '7'",
        "def m = [x: project(':a')]\nm['x'].version = '7'",
        "def m = [x: project(':a')]\nm.each { k, v -> v.version = '7' }",
        "ext.a = project(':a')\next.a.version = '7'",
        "ext.a = project(':a')\na.version = '7'",
        "def f() { project(':a') }\nf().version = '7'",
        "def f() { return project(':a') }\nf().with { version = '7' }",
        "def f = { project(':a') }\nf().version = '7'",
        "def f(p) { p.version = '7' }\nf(project(':a'))",
        "def f(p) { p.with { version = '7' } }\nf(project(':a'))",
        "def f(p, v) { p.version = v }\nf(project(':a'), '7')",
        "def f(p) { configure(p) { version = '7' } }\nf(project(':a'))",
        "class F { static void f(p) { p.version = '7' } }\nF.f(project(':a'))",
        "class F { def p\n void f() { p.version = '7' } }\nnew F(p: project(':a')).f()",
        "class P implements Plugin<Project> { void apply(Project p) { p.version = '7' } }\nproject(':a').apply plugin: P",
        "class P implements Plugin<Project> { void apply(Project p) { p.version = '7' } }\nsubprojects { apply plugin: P }",
        "project(':a').ext.x = 1\nproject(':a').extensions.extraProperties.set('y', 1)\nproject(':a').version = '7'",
        "project(':a') { if (true) version = '7' }",
        "project(':a') { true ? (version = '7') : null }",
        "project(':a') { def v = version = '7' }",
        "project(':a') { version = version = '7' }",
        "gradle.allprojects { if (path == ':a') version = '7' }",
        "gradle.beforeProject { if (it.path == ':a') it.version = '7' }",
        "gradle.beforeProject { p -> p.version = '7' }",
        "gradle.afterProject { p -> p.version = '7' }",
        "gradle.addProjectEvaluationListener(new ProjectEvaluationListener() { void beforeEvaluate(Project p) { p.version = '7' }\n void afterEvaluate(Project p, ProjectState s) { } })",
        "project(':a').beforeEvaluate { it.version = '7' }",
        "project(':a').beforeEvaluate { p -> p.version = '7' }",
        "project(':a').afterEvaluate { p -> p.version = '7' }",
        "project(':a').afterEvaluate { project(':a').version = '7' }",
        "gradle.projectsEvaluated { project(':a').version = '7' }",
        "gradle.projectsEvaluated { g -> g.rootProject.project(':a').version = '7' }",
        "gradle.buildFinished { }\ngradle.taskGraph.whenReady { project(':a').version = '7' }",
        "subprojects { plugins.withId('maven-publish') { version = '7' } }",
        "subprojects { pluginManager.withPlugin('maven-publish') { version = '7' } }",
        "subprojects { plugins.all { version = '7' } }",
        "subprojects { plugins.withType(MavenPublishPlugin) { version = '7' } }",
        "subprojects { plugins.withType(org.gradle.api.publish.maven.plugins.MavenPublishPlugin) { version = '7' } }",
        "subprojects { plugins.whenPluginAdded { version = '7' } }",
        "subprojects { configurations.all { version = '7' } }",
        "subprojects { tasks.all { version = '7' } }",
        "subprojects { tasks.create('x') { version = '7' } }",
        "subprojects { provider { version = '7' }.get() }",
        "subprojects { publishing { version = '7' } }",
        "subprojects { publishing { repositories { version = '7' } } }",
        "subprojects { extensions.configure(PublishingExtension) { version = '7' } }",
        "subprojects { java.util.Optional.of(1).ifPresent { version = '7' } }",
        "subprojects { synchronized (this) { version = '7' } }",
        "apply from: 'x.gradle', to: project(':a')",
        "project(':a').apply from: rootProject.file('x.gradle')",
        "project(':a').apply { from rootProject.file('x.gradle') }",
        "project(':a') { apply { from rootProject.file('x.gradle') } }",
        "subprojects { apply([from: rootProject.file('x.gradle')]) }",
        "subprojects { apply from: \"$rootDir/x.gradle\" }",
        "subprojects { apply from: \"${rootDir}/${'x'}.gradle\" }",
        "subprojects { [1].each { apply from: rootProject.file('x.gradle') } }",
        "subprojects { ['x.gradle'].each { apply from: rootProject.file(it) } }",
        "ext.run = { it.version = '7' }\nsubprojects { run(it) }",
        "ext.run = { it.version = '7' }\nsubprojects.each(run)",
        "ext.run = { version = '7' }\nsubprojects { run.delegate = it; run.resolveStrategy = Closure.DELEGATE_FIRST; run() }",
        "def run = { version = '7' }\nsubprojects { p -> configure(p, run) }",
        "def run = { version = '7' }\nsubprojects { p -> p.configure(p, run) }",
        "def run = { version = '7' }\nproject(':a').with run",
        "def run = { version = '7' }\nsubprojects run",
        "def run = { p -> p.version = '7' }\nrun(project(':a'))",
        "def run = { p -> p.version = '7' }\nrun.call(project(':a'))",
        "def run = { p -> p.version = '7' }\nrun << project(':a')\nrun(project(':a'))",
        "evaluate(new File(rootDir, 'x.gradle'))\nproject(':a').version = '7'",
    ];
    // In Groovy the name is that of the project of the script in these.
    let own = [
        "gradle.beforeProject { version = '7' }",
        "project(':a').beforeEvaluate { version = '7' }",
    ];
    let (known, mut right) = (
        "111110111111111111110000010100000000000010000000000000011111010010101010000000000101000000000000000000000110001000011111011101000000101000111110000000000000101",
        String::new(),
    );
    let mut wrong = Vec::new();
    let all = groovy.iter().map(|w| (w, "g:x@7"));
    for (root, want) in all.chain(own.iter().map(|w| (w, "g:x@1"))) {
        let mut files = build(false, "", &format!("{HEAD}{root}\n"), PUBLISH);
        files.push(("x.gradle".into(), "version = '7'\n".into()));
        match is_honest(&files, want) {
            Ok(known) => right.push(if known { '1' } else { '0' }),
            Err(got) => {
                wrong.push(format!("{root}:\n  {got}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert_eq!(right, known);
}

/// The same in Kotlin.
#[test]
fn a_version_given_in_any_way_in_kotlin_is_read_or_said() {
    let kotlin = [
        "project(\":a\").version = \"7\"",
        "project(\":a\").run { version = \"7\" }",
        "project(\":a\").also { it.version = \"7\" }",
        "project(\":a\").let { p -> p.version = \"7\" }",
        "with(project(\":a\")) { version = \"7\" }",
        "project(\":a\") { version = \"7\" }",
        "project(\":a\") { project.version = \"7\" }",
        "project(\":a\") { this.version = \"7\" }",
        "project(\":a\") { this@project.version = \"7\" }",
        "project(\":a\") { setProperty(\"version\", \"7\") }",
        "project(\":a\").setProperty(\"version\", \"7\")",
        "project(\":a\").setProperty(\"ver\" + \"sion\", \"7\")",
        "project(\":a\").allprojects { version = \"7\" }",
        "project(\":a\").takeIf { true }?.version = \"7\"",
        "project(\":a\").let { it }.version = \"7\"",
        "rootProject.project(\":a\").version = \"7\"",
        "gradle.rootProject.project(\":a\").version = \"7\"",
        "findProject(\":a\")?.version = \"7\"",
        "findProject(\":a\")!!.version = \"7\"",
        "findProject(\":a\")?.let { it.version = \"7\" }",
        "findProject(\":a\")?.run { version = \"7\" }",
        "childProjects[\"a\"]!!.version = \"7\"",
        "childProjects.getValue(\"a\").version = \"7\"",
        "childProjects.values.forEach { it.version = \"7\" }",
        "childProjects.values.first().version = \"7\"",
        "subprojects.first().version = \"7\"",
        "subprojects.first { it.name == \"a\" }.version = \"7\"",
        "subprojects.find { it.name == \"a\" }?.version = \"7\"",
        "subprojects.toList()[0].version = \"7\"",
        "subprojects.elementAt(0).version = \"7\"",
        "subprojects.filter { it.name == \"a\" }.forEach { it.version = \"7\" }",
        "subprojects.filterNot { it.name == \"b\" }.forEach { it.version = \"7\" }",
        "subprojects.sortedBy { it.name }.forEach { it.version = \"7\" }",
        "subprojects.map { it }.forEach { it.version = \"7\" }",
        "subprojects.onEach { it.version = \"7\" }",
        "subprojects.forEach { it.run { version = \"7\" } }",
        "subprojects.forEach { p -> with(p) { version = \"7\" } }",
        "subprojects.asSequence().forEach { it.version = \"7\" }",
        "subprojects.stream().forEach { it.version = \"7\" }",
        "subprojects.all { it.version = \"7\"; true }",
        "subprojects.any { it.version = \"7\"; false }",
        "subprojects.fold(0) { n, p -> p.version = \"7\"; n }",
        "subprojects.withIndex().forEach { (i, p) -> p.version = \"7\" }",
        "subprojects.associateBy { it.name }.forEach { (k, p) -> p.version = \"7\" }",
        "subprojects.toTypedArray().forEach { it.version = \"7\" }",
        "(subprojects - project(\":b\")).forEach { it.version = \"7\" }",
        "(allprojects - rootProject).forEach { it.version = \"7\" }",
        "allprojects.minus(rootProject).forEach { it.version = \"7\" }",
        "configure(subprojects.filter { it.name == \"a\" }) { version = \"7\" }",
        "configure(listOf(project(\":a\"))) { version = \"7\" }",
        "configure(setOf(\"a\", \"b\").map { project(\":$it\") }) { version = \"7\" }",
        "listOf(\"a\", \"b\").forEach { project(\":$it\").version = \"7\" }",
        "listOf(\"a\", \"b\").forEach { project(\":$it\") { version = \"7\" } }",
        "listOf(\"a\", \"b\").map { project(\":$it\") }.forEach { it.version = \"7\" }",
        "listOf(\"a\", \"b\").map(::project).forEach { it.version = \"7\" }",
        "listOf(\":a\").map(::project).forEach { it.version = \"7\" }",
        "for (n in listOf(\"a\")) { project(\":$n\").version = \"7\" }",
        "for (n in listOf(\"a\")) project(\":$n\").version = \"7\"",
        "for (p in subprojects) p.version = \"7\"",
        "for (p in subprojects.filter { it.name == \"a\" }) { p.version = \"7\" }",
        "repeat(1) { project(\":a\").version = \"7\" }",
        "(0..0).forEach { project(\":a\").version = \"7\" }",
        "var i = 0\nwhile (i < 1) { project(\":a\").version = \"7\"; i++ }",
        "when { true -> project(\":a\").version = \"7\" }",
        "when (1) { 1 -> { project(\":a\").version = \"7\" } }",
        "if (true) project(\":a\").version = \"7\" else project(\":b\").version = \"7\"",
        "try { project(\":a\").version = \"7\" } finally { }",
        "val a = project(\":a\")\na.version = \"7\"",
        "val a: Project = project(\":a\")\na.version = \"7\"",
        "val a by lazy { project(\":a\") }\na.version = \"7\"",
        "val a get() = project(\":a\")\na.version = \"7\"",
        "val a: Project get() = project(\":a\")\na.version = \"7\"",
        "val a: Project\n  get() { return project(\":a\") }\na.version = \"7\"",
        "val (a, b) = listOf(project(\":a\"), project(\":b\"))\na.version = \"7\"",
        "val m = mapOf(\"x\" to project(\":a\"))\nm[\"x\"]!!.version = \"7\"",
        "val m = mapOf(\"x\" to project(\":a\"))\nm.forEach { (k, v) -> v.version = \"7\" }",
        "val m = mapOf(\"x\" to project(\":a\"))\nm.values.forEach { it.version = \"7\" }",
        "extra[\"a\"] = project(\":a\")\n(extra[\"a\"] as Project).version = \"7\"",
        "fun f() = project(\":a\")\nf().version = \"7\"",
        "fun f(): Project = project(\":a\")\nf().version = \"7\"",
        "val f = { project(\":a\") }\nf().version = \"7\"",
        "fun f(p: Project) { p.version = \"7\" }\nf(project(\":a\"))",
        "fun f(p: Project) = p.run { version = \"7\" }\nf(project(\":a\"))",
        "fun f(p: Project, v: String) { p.version = v }\nf(project(\":a\"), \"7\")",
        "fun Project.f() { version = \"7\" }\nproject(\":a\").f()",
        "fun Project.f() = run { version = \"7\" }\nproject(\":a\").f()",
        "fun Project.f(v: String) { version = v }\nsubprojects { f(\"7\") }",
        "fun Iterable<Project>.f() = forEach { it.version = \"7\" }\nsubprojects.f()",
        "fun Iterable<Project>.f() { forEach { it.version = \"7\" } }\nsubprojects.f()",
        "object F { fun f(p: Project) { p.version = \"7\" } }\nF.f(project(\":a\"))",
        "class F(val p: Project) { fun f() { p.version = \"7\" } }\nF(project(\":a\")).f()",
        "class F(val p: Project) { init { p.version = \"7\" } }\nF(project(\":a\"))",
        "class P : Plugin<Project> { override fun apply(p: Project) { p.version = \"7\" } }\nproject(\":a\").apply<P>()",
        "class P : Plugin<Project> { override fun apply(target: Project) { target.version = \"7\" } }\nsubprojects { apply<P>() }",
        "class P : Plugin<Project> { override fun apply(target: Project) = target.run { version = \"7\" } }\nsubprojects { apply<P>() }",
        "class P : Plugin<Project> { override fun apply(target: Project) { with(target) { version = \"7\" } } }\nsubprojects { apply<P>() }",
        "subprojects { version = \"7\" }",
        "subprojects { val v = \"7\"; version = v }",
        "subprojects { val version = \"3\"; this.version = \"7\" }",
        "subprojects { val version = \"7\"; project.version = version }",
        "subprojects { rootProject.project(\":a\").version = \"7\" }",
        "subprojects { parent!!.subprojects.forEach { it.version = \"7\" } }",
        "gradle.allprojects { if (path == \":a\") version = \"7\" }",
        "gradle.beforeProject { version = \"7\" }",
        "gradle.beforeProject { this.version = \"7\" }",
        "gradle.beforeProject(Action<Project> { version = \"7\" })",
        "gradle.afterProject { version = \"7\" }",
        "gradle.projectsEvaluated { project(\":a\").version = \"7\" }",
        "gradle.projectsEvaluated { rootProject.project(\":a\").version = \"7\" }",
        "gradle.projectsEvaluated { allprojects { if (path == \":a\") version = \"7\" } }",
        "project(\":a\").beforeEvaluate { version = \"7\" }",
        "project(\":a\").afterEvaluate { version = \"7\" }",
        "project(\":a\").afterEvaluate { project.version = \"7\" }",
        "subprojects { afterEvaluate { version = \"7\" } }",
        "subprojects { plugins.withId(\"maven-publish\") { version = \"7\" } }",
        "subprojects { pluginManager.withPlugin(\"maven-publish\") { version = \"7\" } }",
        "subprojects { plugins.withType<MavenPublishPlugin> { version = \"7\" } }",
        "subprojects { plugins.withType<org.gradle.api.publish.maven.plugins.MavenPublishPlugin> { version = \"7\" } }",
        "subprojects { plugins.withType(MavenPublishPlugin::class.java) { version = \"7\" } }",
        "subprojects { plugins.withType<MavenPublishPlugin>().configureEach { version = \"7\" } }",
        "subprojects { plugins.all { version = \"7\" } }",
        "subprojects { configurations.all { version = \"7\" } }",
        "subprojects { tasks.create(\"x\") { version = \"7\" } }",
        "subprojects { tasks.withType<DefaultTask> { version = \"7\" } }",
        "subprojects { configure<PublishingExtension> { version = \"7\" } }",
        "subprojects { the<PublishingExtension>().apply { version = \"7\" } }",
        "subprojects { the<PublishingExtension>().repositories { version = \"7\" } }",
        "subprojects { provider { version = \"7\"; 1 }.get() }",
        "subprojects { listOf(1).forEach { version = \"7\" } }",
        "subprojects { listOf(1).map { version = \"7\" } }",
        "subprojects { run { version = \"7\" } }",
        "subprojects { run { run { version = \"7\" } } }",
        "subprojects { also { it.version = \"7\" } }",
        "subprojects { project.also { p -> p.version = \"7\" } }",
        "subprojects { extra.apply { version = \"7\" } }",
        "subprojects { extra.apply { set(\"x\", 1); version = \"7\" } }",
        "subprojects { ext { version = \"7\" } }\nfun Project.ext(f: Project.() -> Unit) = f()",
        "subprojects { layout.run { version = \"7\" } }",
        "subprojects { java.util.Optional.of(1).ifPresent { version = \"7\" } }",
        "subprojects { apply(from = rootProject.file(\"x.gradle.kts\")) }",
        "subprojects { apply { from(rootProject.file(\"x.gradle.kts\")) } }",
        "subprojects { listOf(\"x.gradle.kts\").forEach { apply(from = rootProject.file(it)) } }",
        "subprojects { apply(mapOf(\"from\" to rootProject.file(\"x.gradle.kts\"))) }",
        "apply { from(\"x.gradle.kts\"); to(project(\":a\")) }",
        "val f: Project.() -> Unit = { version = \"7\" }\nproject(\":a\").f()",
        "val f: Project.() -> Unit = { version = \"7\" }\nproject(\":a\").run(f)",
        "val f: Project.() -> Unit = { version = \"7\" }\nproject(\":a\").apply(f)",
        "val f: Project.() -> Unit = { version = \"7\" }\nproject(\":a\", f)",
        "val f: (Project) -> Unit = { it.version = \"7\" }\nsubprojects.forEach(f)",
        "val f: (Project) -> Unit = { p -> p.version = \"7\" }\nf(project(\":a\"))",
        "val f = fun(p: Project) { p.version = \"7\" }\nf(project(\":a\"))",
        "val f = fun Project.() { version = \"7\" }\nproject(\":a\").f()",
    ];
    // `apply` of a project is a function of its own, and the name that of the script.
    let own = [
        "project(\":a\").apply { version = \"7\" }",
        "project(\":a\").takeIf { true }?.apply { version = \"7\" }",
        "childProjects[\"a\"]?.apply { version = \"7\" }",
        "subprojects.single { it.name == \"a\" }.apply { version = \"7\" }",
        "subprojects.forEach { p -> p.apply { version = \"7\" } }",
        "val a = project(\":a\")\na.apply { version = \"7\" }",
        "fun f(): Project { return project(\":a\") }\nf().apply { version = \"7\" }",
    ];
    let (known, mut right) = (
        "111111110110100000000000000000110001100000000100110000000000010101100000000000000000000000000000111000100001011111111010000011001011111101011010000000001111111",
        String::new(),
    );
    let mut wrong = Vec::new();
    let all = kotlin.iter().map(|w| (w, "g:x@7"));
    for (root, want) in all.chain(own.iter().map(|w| (w, "g:x@1"))) {
        let mut files = build(true, "", &format!("{KOTLIN}{root}\n"), KPUBLISH);
        files.push(("x.gradle.kts".into(), "version = \"7\"\n".into()));
        match is_honest(&files, want) {
            Ok(known) => right.push(if known { '1' } else { '0' }),
            Err(got) => {
                wrong.push(format!("{root}:\n  {got}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert_eq!(right, known);
}

/// What takes publications away, or adds them, by the container itself.
#[test]
fn what_changes_the_container_is_said() {
    let two = "publishing.publications { m(MavenPublication) { artifactId = 'x' } }\npublishing.publications { n(MavenPublication) { artifactId = 'y' } }\n";
    for (change, open) in [
        (
            "publishing.publications.remove(publishing.publications.n)",
            true,
        ),
        ("publishing.publications.removeIf { it.name == 'n' }", true),
        ("publishing.publications.removeAll { it.name == 'n' }", true),
        ("publishing.publications.clear()", true),
        (
            "publishing.publications -= publishing.publications.n",
            false,
        ),
        ("publishing.publications += other", true),
        ("publishing.publications << other", true),
        ("publishing.publications.add(other)", true),
        ("publishing.publications.addAll(others)", true),
        ("publishing { publications { addAll(others) } }", true),
        ("publishing { publications { make('z') } }", true),
        ("println(publishing.publications.size())", false),
        ("publishing { publications { println('x') } }", false),
        ("publishing.publications.names.each { println it }", false),
    ] {
        let files = build(false, "", HEAD, &format!("{two}{change}\n"));
        let got = names(&files);
        let is = got.split(' ').any(|x| x.starts_with("a~") || x == "a?");
        assert_eq!(is, open, "{change}: {got}");
    }
}

/// Builds that were found by trying many: what `:a` has, or that it is not known.
#[test]
fn the_order_of_blocks_in_blocks_is_read_or_said() {
    let own = "publishing { publications { m(MavenPublication) { artifactId = 'x'\n version = \"${project.version}-m\" } } }\n";
    for (root, want) in [
        (
            format!(
                "allprojects {{ {own} allprojects.each {{ p -> p.version = '3' }}\n version = '2' }}"
            ),
            "g:x@3-m",
        ),
        (
            format!(
                "allprojects {{ allprojects.each {{ p -> p.version = '3' }}\n {own} version = '2' }}"
            ),
            "g:x@3-m",
        ),
        (
            format!(
                "allprojects {{ def f = {{ allprojects.each {{ p -> p.version = '3' }} }}\n {own} f()\n version = '2' }}"
            ),
            "g:x@3-m",
        ),
        (
            format!(
                "subprojects {{ apply plugin: 'java'\n version = rootProject.version }}\nsubprojects {{ {own} }}"
            ),
            "g:x@1-m",
        ),
    ] {
        let files = build(false, "", &format!("{HEAD}{root}\n"), "");
        assert!(is_honest(&files, want).is_ok(), "{root}: {}", names(&files));
    }
}

/// What another extension is cast to says nothing of publications.
#[test]
fn another_extension_is_not_the_one_for_publications() {
    for (own, some) in [
        (
            "(extensions.getByName(\"signing\") as SigningExtension).run { isRequired = false }",
            false,
        ),
        (
            "(extensions.getByName(\"publishing\") as PublishingExtension).run { publications { make() } }",
            true,
        ),
    ] {
        let root = "plugins { `maven-publish`\n signing }\ngroup = \"g\"\n";
        let files = build(true, "", &format!("{root}{KPUBLISH}"), own);
        let got = names(&files);
        let noted = got
            .split(' ')
            .any(|x| x == "a?" || x.starts_with("a~") || x.starts_with("a="));
        assert_eq!(noted, some, "{own}: {got}");
        assert!(some || got == ".=g:x", "{own}: {got}");
    }
}

/// The version of the root project is no guess for one whose own is not read.
#[test]
fn a_version_that_is_not_read_is_not_that_of_the_root() {
    let root = "version = '5'\ngroup = 'g'\nallprojects { apply plugin: 'maven-publish' }\n";
    let own = format!("group = 'g'\nversion = work()\n{PUBLISH}");
    assert_eq!(names(&build(false, "", root, &own)), "a=g:x");
}

/// A block for others in a build whose settings are not read in full is perhaps for some.
#[test]
fn a_block_for_projects_that_are_not_known_is_not_certain() {
    let files = [
        (
            "settings.gradle",
            "rootProject.name = 'r'\nmore.each { include it }\n",
        ),
        (
            "build.gradle",
            "subprojects { dependencies { implementation 'g:v:1' } }\n",
        ),
    ];
    let files = files.map(|(p, t)| (p.to_string(), t.to_string()));
    assert_eq!(super::blocks::rows(&read(&files)), ".?");
}

/// A variable that holds the publications: what it is used for is not that of others.
#[test]
fn a_variable_for_the_publications_is_said() {
    let own = "val pubs = extensions.getByType<PublishingExtension>().publications\npubs.create<MavenPublication>(\"m\") { artifactId = \"x\" }\n";
    let got = names(&build(true, "", KOTLIN, own));
    assert_eq!(got, "a=g:a@1 a?");
}

/// Something in brackets that a block is called on is no publication of a project.
#[test]
fn a_build_without_publications_has_none() {
    for text in [
        "val v = \"some\"()?.let { it }",
        "(subprojects - project(\":b\")).forEach { println(it) }",
        "(tasks.findByName(\"jar\") as Jar).apply { enabled = false }",
    ] {
        let root = format!("plugins {{ java }}\ngroup = \"g\"\n{text}\n");
        assert_eq!(names(&build(true, "", &root, "")), "", "{text}");
    }
}

/// One with dependencies alone gives no names, whatever the id is.
#[test]
fn a_plugin_that_names_nothing_leaves_the_names_as_they_are() {
    let conv = "plugins { id 'java' }\ndependencies { implementation 'g:v:1' }\n";
    let own = format!("def n = 'conv'\napply plugin: n\n{PUBLISH}");
    let mut files = build(false, "", HEAD, &own);
    files.push(("buildSrc/src/main/groovy/conv.gradle".into(), conv.into()));
    assert_eq!(is_honest(&files, "g:x@1"), Ok(true));
}

/// A block for the projects of one that a condition picks is for those of that one.
#[test]
fn the_projects_below_one_that_is_picked_are_its_own() {
    let forms = [
        "subprojects.each { p -> if (p.name == 'a') { p.allprojects.each { q -> q.version = '7' } } }",
        "subprojects.each { p -> if (p.name == 'a') { p.allprojects { version = '7' } } }",
        "subprojects.each { p -> if (p.name == 'a') { configure(p.allprojects) { version = '7' } } }",
        "subprojects { p -> if (name == 'a') { p.allprojects.each { q -> q.version = '7' } } }",
        "subprojects { if (name == 'a') { allprojects { version = '7' } } }",
        "subprojects { if (name == 'a') { allprojects.each { q -> q.version = '7' } } }",
        "subprojects { if (name == 'a') { for (q in allprojects) { q.version = '7' } } }",
        "subprojects.findAll { it.name == 'a' }.each { p -> p.allprojects.each { q -> q.version = '7' } }",
        "subprojects.findAll { it.name == 'a' }.each { p -> p.allprojects { version = '7' } }",
        "subprojects.findAll { it.name == 'a' }.each { p -> for (q in p.allprojects) { q.version = '7' } }",
        "subprojects.findAll { it.name == 'a' }.each { p -> p.with { allprojects.each { q -> q.version = '7' } } }",
        "subprojects.findAll { it.name == 'a' }.each { it.allprojects.each { q -> q.version = '7' } }",
        "subprojects.findAll { it.name == 'a' }.each { p -> configure(p) { allprojects { version = '7' } } }",
        "configure(subprojects.findAll { it.name == 'a' }) { allprojects { version = '7' } }",
        "configure(subprojects.findAll { it.name == 'a' }) { allprojects.each { q -> q.version = '7' } }",
        "configure(subprojects.findAll { it.name == 'a' }) { p -> p.allprojects.each { q -> q.version = '7' } }",
        "for (p in subprojects) { if (p.name == 'a') { p.allprojects.each { q -> q.version = '7' } } }",
        "subprojects.each { p -> if (p.name != 'a') return\n p.allprojects.each { q -> q.version = '7' } }",
    ];
    let mut wrong = Vec::new();
    for root in forms {
        let mut files = build(false, "", &format!("{HEAD}{root}\n"), PUBLISH);
        for f in files
            .iter_mut()
            .filter(|f| f.0.contains("/c/") || f.0.starts_with("b/"))
        {
            f.1 = PUBLISH.into();
        }
        let out = read(&files);
        for (at, want) in [("a", "7"), ("a/c", "7"), ("b", "1")] {
            let is = |p: &&crate::model::Publication| out.modules[p.module.0 as usize].path == at;
            let has = out
                .publications
                .iter()
                .find(is)
                .and_then(|p| p.version.clone());
            let noted = out.diagnostics.iter().any(|d| {
                let own = d.provenance.path == format!("{at}/build.gradle");
                own && d.message.starts_with("version of ")
            });
            if has.as_deref() != Some(want) && !noted {
                wrong.push(format!("{root}: {at} {has:?}, not {want}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// `each` alone in a block for the publications is in Groovy a function of the script,
/// which it runs once for itself: what it sets is of the project.
#[test]
fn a_loop_without_a_receiver_is_for_the_script() {
    let m = "m(MavenPublication) { artifactId = 'x' }";
    for (own, want) in [
        (
            format!("publishing {{ publications {{ {m}\n each {{ it.version = '3' }} }} }}"),
            "g:x@3",
        ),
        (
            format!("publishing {{ publications {{ {m}\n each {{ p -> p.version = '3' }} }} }}"),
            "g:x@3",
        ),
        (
            format!("publishing {{ publications {{ {m}\n each {{ version = '3' }} }} }}"),
            "g:x@3",
        ),
        (
            format!("publishing {{ publications {{ {m}\n version = '3' }} }}"),
            "g:x@3",
        ),
        (
            format!(
                "publishing {{ publications {{ {m}\n each {{ it.version = '3' }} }} }}\nversion = '4'"
            ),
            "g:x@4",
        ),
        (
            format!(
                "publishing {{ publications {{ each {{ it.version = '3' }} }} }}\nversion = '4'\npublishing {{ publications {{ {m} }} }}"
            ),
            "g:x@4",
        ),
    ] {
        assert_eq!(
            is_honest(&build(false, "", HEAD, &own), want),
            Ok(true),
            "{own}"
        );
    }
    let own = format!(
        "publishing {{ publications {{ {m}\n findAll {{ it.name == 'm' }}.each {{ it.version = '3' }} }} }}"
    );
    assert_eq!(is_honest(&build(false, "", HEAD, &own), "g:x@1"), Ok(false));
}

/// The version of a publication is not that of the project, by whatever its block is.
#[test]
fn a_version_in_the_block_of_a_publication_is_its_own() {
    let make = "create<MavenPublication>(\"m\")";
    for block in [
        format!("{make} {{ version = \"3\"\n artifactId = \"x\" }}"),
        format!("{make}.apply {{ version = \"3\"\n artifactId = \"x\" }}"),
        "maybeCreate<MavenPublication>(\"m\").apply { version = \"3\"\n artifactId = \"x\" }"
            .to_string(),
        format!("{make}.run {{ version = \"3\"\n artifactId = \"x\" }}"),
        format!("{make}.also {{ it.version = \"3\"\n it.artifactId = \"x\" }}"),
    ] {
        let own = format!(
            "publishing {{ publications {{ {block}\n create<MavenPublication>(\"n\") {{ artifactId = \"y\" }} }} }}\n"
        );
        let got = names(&build(
            true,
            "",
            KOTLIN,
            &format!("plugins {{ `maven-publish` }}\n{own}"),
        ));
        assert_eq!(got, "a=g:x@3 a=g:y@1", "{block}");
    }
}
