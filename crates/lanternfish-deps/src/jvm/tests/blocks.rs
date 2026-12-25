//! Blocks of a Gradle script for other projects: which project has the rows,
//! the values and the plugins. What is wanted is what Gradle 8.14 says of the
//! same build.

use super::*;

pub(super) const D: &str = "dependencies { implementation \"g:v:1\" }";
pub(super) const KD: &str = "dependencies { add(\"implementation\", \"g:v:1\") }";

/// The rows of `g:v` by the folder of their project: with `?` when it may not
/// have it, and with the version when it is not 1, `~` before one that is not
/// certain.
pub(super) fn rows(out: &ParseOutput) -> String {
    let rows = out
        .dependencies
        .iter()
        .filter(|d| d.coordinate.name == "g:v");
    let mut all: Vec<String> = rows
        .map(|d| {
            let at = match out.modules[d.module.0 as usize].path.as_str() {
                "" => ".",
                at => at,
            };
            let c = d.constraint.as_ref().expect("a version");
            let v = match (d.use_unknown, c.parsed, c.raw.as_str()) {
                (true, ..) => "?".to_string(),
                (_, true, "1") => String::new(),
                (_, true, v) => format!("={v}"),
                (_, false, _) => "~".into(),
            };
            format!("{at}{v}")
        })
        .collect();
    all.sort();
    all.join(" ")
}

/// A build of `:a`, `:a:c` and `:b` with the root script `root`, the script `a`
/// of `:a`, `more` in the settings, and `v=1` for every project.
pub(super) fn build(kotlin: bool, more: &str, root: &str, a: &str) -> Vec<(String, String)> {
    let kts = if kotlin { ".kts" } else { "" };
    let include = "rootProject.name = \"r\"\ninclude(\"a\", \"b\", \"a:c\")\n";
    vec![
        (
            format!("settings.gradle{kts}"),
            format!("{include}{more}\n"),
        ),
        (format!("build.gradle{kts}"), format!("{root}\n")),
        (format!("a/build.gradle{kts}"), format!("{a}\n")),
        (format!("a/c/build.gradle{kts}"), String::new()),
        (format!("b/build.gradle{kts}"), String::new()),
        ("gradle.properties".into(), "v=1\n".into()),
    ]
}

pub(super) fn read(files: &[(String, String)]) -> ParseOutput {
    let spec: Vec<(&str, &str)> = files.iter().map(|(p, t)| (&p[..], &t[..])).collect();
    run(&spec)
}

pub(super) fn groovy(root: &str) -> String {
    rows(&read(&build(false, "", root, "")))
}

pub(super) fn kotlin(root: &str) -> String {
    rows(&read(&build(true, "", root, "")))
}

#[test]
fn a_block_gives_its_rows_to_the_projects_that_it_is_for() {
    let mut wrong = Vec::new();
    for (root, want) in [
        ("project(':a') { D }", "a"),
        ("project('a') { D }", "a"),
        ("project(':a', { D })", "a"),
        ("project(':a').dependencies { implementation 'g:v:1' }", "a"),
        ("project(':a').with { D }", "a"),
        ("project(':a').afterEvaluate { p -> p.D }", "a"),
        ("project(':a') { project('c') { D } }", "a/c"),
        ("project(':a') { project(':b') { D } }", "b"),
        ("project(':a') { subprojects { D } }", "a/c"),
        ("rootProject.project(':a') { D }", "a"),
        ("configure(project(':a')) { D }", "a"),
        ("configure(project(':a'), { D })", "a"),
        ("configure(rootProject) { D }", "."),
        ("configure([rootProject]) { D }", "."),
        ("configure([project(':a'), project(':b')]) { D }", "a b"),
        ("configure([rootProject] + subprojects) { D }", ". a a/c b"),
        ("configure([project(':a')] + subprojects) { D }", "a a/c b"),
        ("configure(rootProject.allprojects) { D }", ". a a/c b"),
        ("configure(project(':a').subprojects) { D }", "a/c"),
        ("configure subprojects, { D }", "a a/c b"),
        ("subprojects({ D })", "a a/c b"),
        ("subprojects { project(':b') { D } }", "b"),
        ("allprojects { subprojects { D } }", "a a/c b"),
        ("subprojects { allprojects { D } }", "a a/c b"),
        ("subprojects { this.D }", "."),
        ("configure([project(':a'), project(':a')]) { D }", "a"),
        ("configure([rootProject, project(':gone')]) { D }", "."),
        ("configure([rootProject, project(\":a$x\")]) { D }", ".?"),
        (
            "configure(allprojects + project(\":a$x\")) { D }",
            ".? a/c? a? b?",
        ),
        (
            "configure([project(':a')] + subprojects.findAll { q }) { D }",
            "a a/c? b?",
        ),
        (
            "configure([project(':b')] + subprojects - project(':b')) { D }",
            ".?",
        ),
        // The closure of a loop runs as the script; its parameter is a project.
        ("subprojects.each { D }", "."),
        ("subprojects.each { project -> D }", "."),
        ("subprojects.each { it.D }", "a a/c b"),
        ("subprojects.each { p -> p.D }", "a a/c b"),
        ("subprojects.each { project -> project.D }", "a a/c b"),
        ("subprojects { p -> p.D }", "a a/c b"),
        (
            "subprojects.findAll { it.name != 'b' }.each { it.D }",
            "a a/c",
        ),
        ("for (p in subprojects) { p.D }", "a a/c b"),
        ("for (Project p : subprojects) { p.D }", "a a/c b"),
        // `apply` of a project is for what it applies.
        ("project(':a').apply { D }", "."),
        // Something else than a project.
        ("subprojects { tasks.x.configure { D } }", "a a/c b"),
        ("extensions.configure(X) { D }", "."),
        ("things.each { it.D }", "."),
        // Which project it is is not known.
        ("project(\":$x\") { D }", ".?"),
        ("def p = project(':a')\np.D", ".?"),
        ("childProjects.a.D", ".?"),
        ("subprojects.each { it.parent.D }", ".?"),
        ("gradle.afterProject { p -> p.D }", ".?"),
        ("configure(x) { D }", ".?"),
        ("configure([project(':a'), x]) { D }", ".?"),
        (
            "configure(subprojects + project(':a') - project(':b')) { D }",
            "a/c? a? b?",
        ),
        ("project(\":a$x\") { D }", ".?"),
        ("project(\":a:${x.y}\") { D }", ".?"),
        // None of those with a script can be it, or it has none.
        ("project(\":z_$x\") { D }", "."),
        ("project(\":a:z_$x.y\") { D }", "."),
        // One that has no script is not there: the script keeps the row.
        ("project(':gone') { D }", "."),
        ("configure([project(':a'), project(':gone')]) { D }", ". a"),
    ] {
        let of = groovy(&root.replace('D', D));
        if of != want {
            wrong.push(format!("{root}: {of}, not {want}"));
        }
    }
    for (root, want) in [
        ("project(\":a\") { D }", "a"),
        ("project(\":a\").run { D }", "a"),
        ("project(\":a\").apply { D }", "."),
        ("project(\":a\").afterEvaluate { D }", "a"),
        ("project(\":a\").let { it.D }", "a"),
        ("project(\":a\").also { p -> p.D }", "a"),
        ("with(project(\":a\")) { D }", "a"),
        ("findProject(\":a\")?.D", ".?"),
        ("subprojects.forEach { D }", "."),
        ("subprojects.forEach { it.D }", "a a/c b"),
        ("subprojects.forEach { p: Project -> p.D }", "a a/c b"),
        (
            "subprojects.filter { it.name != \"b\" }.forEach { it.D }",
            "a a/c",
        ),
        ("for (p in subprojects) { p.D }", "a a/c b"),
        ("configure(listOf(rootProject)) { D }", "."),
        (
            "configure(setOf(project(\":a\"), project(\":b\"))) { D }",
            "a b",
        ),
        (
            "configure(listOf(rootProject) + subprojects) { D }",
            ". a a/c b",
        ),
        ("kotlin.sourceSets.main.D", "."),
    ] {
        let of = kotlin(&root.replace('D', KD));
        if of != want {
            wrong.push(format!("{root}: {of}, not {want}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn a_block_in_a_project_between_is_for_those_below_it() {
    for (a, want) in [
        ("subprojects { D }", "a/c"),
        ("allprojects { D }", "a a/c"),
        ("rootProject.subprojects { D }", "a a/c b"),
        ("rootProject.D", "."),
        ("rootProject.subprojects { allprojects { D } }", "a a/c b"),
        ("gradle.allprojects { D }", ". a a/c b"),
        ("project(':b') { D }", "b"),
        ("project('c') { D }", "a/c"),
        (
            "configure(subprojects.findAll { it.name != 'c' }) { D }",
            "a?",
        ),
        ("project(':gone') { D }", "a"),
        ("subprojects { project(':a') { D } }", "a"),
    ] {
        let of = rows(&read(&build(false, "", "", &a.replace('D', D))));
        assert_eq!(of, want, "{a}");
    }
}

/// Nothing in a block or a loop over projects runs without one: `:b` has none
/// below it.
#[test]
fn a_block_without_a_project_gives_nothing_for_sure() {
    for (b, want) in [
        ("subprojects { D }", "b?"),
        ("allprojects { D }", "b"),
        ("subprojects { project(':a') { D } }", "a?"),
        ("subprojects { project(':b') { D } }", "b?"),
        ("allprojects { project(':a') { D } }", "a"),
        ("configure(subprojects) { project(':a') { D } }", "a?"),
        (
            "configure(subprojects.findAll { q }) { project(':a') { D } }",
            "a?",
        ),
        ("subprojects.each { D }", "b?"),
        ("for (p in subprojects) { D }", "b?"),
        ("subprojects.each { p -> p.D }", "b?"),
        ("(allprojects - project(':a')).each { it.D }", "b"),
    ] {
        let mut files = build(false, "", "", "");
        let own = files
            .iter_mut()
            .find(|(p, _)| p == "b/build.gradle")
            .unwrap();
        own.1 = b.replace('D', D);
        assert_eq!(rows(&read(&files)), want, "{b}");
    }
    // One that need not be there.
    let mut files = build(false, "if (q) { include 'b:d' }", "", "");
    let own = files
        .iter_mut()
        .find(|(p, _)| p == "b/build.gradle")
        .unwrap();
    own.1 = format!("subprojects {{ {D} }}");
    assert_eq!(rows(&read(&files)), "b?");
    // Without a settings script it is not known which projects there are.
    let mut files = build(false, "", &format!("subprojects {{ {D} }}"), "");
    files.retain(|(p, _)| p == "build.gradle");
    assert_eq!(rows(&read(&files)), ".");
}

/// A build fact says nothing for sure that the row leaves open.
#[test]
fn a_build_fact_is_not_surer_than_its_row() {
    for (root, want) in [
        ("allprojects.each { it.D }", Some("1")),
        ("allprojects.findAll { q }.each { it.D }", None),
        ("allprojects.findAll { it.name != 'r' }.each { it.D }", None),
        ("project(':a') { D }", None),
        ("project(':gone') { D }", Some("1")),
        ("project(\":$x\") { D }", None),
        ("subprojects.each { D }", Some("1")),
    ] {
        let files = build(false, "", &root.replace('D', D), "");
        let files = files.iter().map(|(p, t)| (&p[..], t.clone())).collect();
        let of = crate::jvm::certain_tests::fact(&files, "build.gradle", "g:v");
        assert_eq!(of.as_deref(), want, "{root}");
    }
    // `:b` has none below it.
    for (b, want) in [
        ("project(':b') { D }", Some("1")),
        ("for (p in subprojects) { D }", None),
        ("for (p in subprojects) { project(':b') { D } }", None),
    ] {
        let mut files = build(false, "", "", "");
        files[4].1 = b.replace('D', D);
        let files = files.iter().map(|(p, t)| (&p[..], t.clone())).collect();
        let of = crate::jvm::certain_tests::fact(&files, "b/build.gradle", "g:v");
        assert_eq!(of.as_deref(), want, "{b}");
    }
}

/// A project between that need not be the one of its script: what it has for
/// another one stays with it, and the other one has a note.
#[test]
fn what_a_script_of_an_unknown_project_gives_is_noted() {
    let of = |more: &str| {
        let files = build(false, more, "", &format!("project(':a:c') {{ {D} }}"));
        let noted = notes_of(&files).iter().any(|p| p == "a/c/build.gradle");
        (rows(&read(&files)), noted)
    };
    assert_eq!(of(""), ("a/c".to_string(), false));
    // The script in `a` can be that of `:b`.
    let gated = "if (q) { project(':b').projectDir = file('a') }";
    assert_eq!(of(gated), ("a?".to_string(), true));
}

/// A convention script does the same for each project that has it, with the
/// values of that.
#[test]
fn a_convention_script_that_several_projects_have_gives_no_sure_value_to_others() {
    let of = |text: &str, both: bool| {
        let mut files = build(false, "", "", "apply plugin: 'c'");
        if both {
            files[4].1 = "apply plugin: 'c'".into();
        }
        files.push(("a/gradle.properties".into(), "v=2\n".into()));
        files.push(("buildSrc/src/main/groovy/c.gradle".into(), text.into()));
        rows(&read(&files))
    };
    let v = "rootProject.subprojects.each { it.dependencies { implementation \"g:v:$v\" } }";
    assert_eq!(of(v, false), "a/c=2 a=2 b=2");
    assert_eq!(of(v, true), "a/c? a? b?");
    let plain = v.replace("$v", "1");
    assert_eq!(of(&plain, false), "a a/c b");
}

/// The names in a block are those of the project that it is run as.
#[test]
fn a_block_has_the_values_of_its_projects() {
    let v = "dependencies { implementation \"g:v:$v\" }";
    for (root, want) in [
        ("ext.v = '2'\nconfigure([rootProject]) { D }", ".=2"),
        (
            "ext.v = '2'\nconfigure([rootProject] + subprojects) { D }",
            ".=2 a a/c b",
        ),
        (
            "ext.v = '2'\nconfigure(rootProject.allprojects) { D }",
            ".=2 a a/c b",
        ),
        ("ext.v = '2'\nrootProject.allprojects { D }", ".=2 a a/c b"),
        ("ext.v = '2'\nconfigure(project(':b'), { D })", "b"),
        ("ext.v = '2'\nproject(':b') { D }", "b"),
        ("ext.v = '2'\nproject(':b').D", "b=2"),
        ("ext.v = '2'\nsubprojects { p -> p.D }", "a a/c b"),
        ("ext.v = '2'\nsubprojects.each { it.D }", "a/c=2 a=2 b=2"),
        // It is set after the block, or that is not known.
        ("configure([rootProject]) { D }\next.v = '2'", ".~"),
    ] {
        assert_eq!(groovy(&root.replace('D', v)), want, "{root}");
    }
    // Each has its own when the block names it.
    for (root, want) in [
        ("subprojects { p -> p.D }", "a/c b a=2"),
        ("subprojects { D }", "a/c b a=2"),
        ("subprojects.each { p -> p.D }", "a a/c b"),
    ] {
        let mut files = build(false, "", &root.replace('D', v), "");
        files.push(("a/gradle.properties".into(), "v=2\n".into()));
        let of = rows(&read(&files));
        let mut want: Vec<&str> = want.split(' ').collect();
        want.sort_unstable();
        assert_eq!(of, want.join(" "), "{root}");
    }
    let kts = "extra[\"v\"] = \"2\"\nconfigure(listOf(rootProject)) { dependencies { add(\"api\", \"g:v:${property(\"v\")}\") } }";
    assert_eq!(kotlin(kts), ".=2");
    // Of the root, before and after that is given the value.
    for name in ["$rootProject.v", "${rootProject.v}"] {
        let of = format!("dependencies {{ implementation \"g:v:{name}\" }}");
        let run = |root: &str| groovy(&root.replace('D', &of));
        assert_eq!(run("ext.v = '2'\nproject(':b') { D }"), "b=2", "{name}");
        assert_eq!(run("project(':b') { D }\next.v = '2'"), "b~", "{name}");
        assert_eq!(
            run("configure([rootProject]) { D }\next.v = '2'"),
            ".~",
            "{name}"
        );
    }
}

/// The scope comes from the configuration, and from a source set or a test
/// suite, not from the name of anything else.
#[test]
fn only_a_source_set_makes_a_dependency_one_of_the_tests() {
    use Scope::{Compile, Test};
    let mut wrong = Vec::new();
    for (root, want) in [
        ("project(\":x-test\") { D }", Compile),
        ("project(\":x-test\").D", Compile),
        ("project(\":x-test\") { subprojects { D } }", Compile),
        ("rootProject.project(\":x-test\") { D }", Compile),
        ("configure(project(\":x-test\")) { D }", Compile),
        ("with(project(\":x-test\")) { D }", Compile),
        ("configure(testProjects) { D }", Compile),
        ("testProjects.forEach { D }", Compile),
        ("testProject.D", Compile),
        (
            "plugins { id(\"java-test-fixtures\") }\nplugins.withId(\"java-test-fixtures\") { D }",
            Compile,
        ),
        ("if (hasTests) { D }", Compile),
        ("if (\"test\" in name) { D }", Compile),
        (
            "project(\":x-test\") { dependencies { testImplementation(\"g:v:1\") } }",
            Test,
        ),
        (
            "kotlin { sourceSets { val commonMain by getting { D } } }",
            Compile,
        ),
        (
            "kotlin { sourceSets { val commonTest by getting { D } } }",
            Test,
        ),
        ("kotlin { sourceSets { commonTest { D } } }", Test),
        ("kotlin { sourceSets { commonTest.D } }", Test),
        ("kotlin { sourceSets.commonTest.D }", Test),
        ("kotlin { sourceSets.named(\"jvmTest\") { D } }", Test),
        ("kotlin { sourceSets[\"jvmTest\"].D }", Test),
        ("kotlin.sourceSets.getByName(\"jvmTest\").D", Test),
        (
            "testing { suites { val test by getting(JvmTestSuite::class) { D } } }",
            Test,
        ),
        (
            "testing { suites { register<JvmTestSuite>(\"functional\") { D } } }",
            Test,
        ),
        ("testing.suites.register(\"functional\") { D }", Test),
        ("sourceSets.test.java.srcDirs()\nD", Compile),
        ("sourceSets.named(\"test\")\nD", Compile),
        (
            "kotlin {\n lib(\"x.test\")\n sourceSets {\n all { }\n commonMain.D } }",
            Compile,
        ),
        ("kotlin.sourceSets\n.commonTest\n.D", Test),
        (
            "project(\":x-test\") { testing { suites { named(\"test\") { D } } } }",
            Test,
        ),
    ] {
        let script = root.replace('D', "dependencies { implementation(\"g:v:1\") }");
        let out = run(&[
            ("settings.gradle.kts", "include(\"x-test\")\n"),
            ("build.gradle.kts", &script),
            ("x-test/build.gradle.kts", "\n"),
        ]);
        let of = out.dependencies.iter().find(|d| d.coordinate.name == "g:v");
        let of = of.map(|d| d.scope);
        if of != Some(want) {
            wrong.push(format!("{root}: {of:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// What each project publishes, in a build where one does so in plain sight.
fn published(root: &str, a: &str) -> String {
    let all = format!("allprojects {{ group = 'g' }}\n{root}");
    let mut files = build(false, "", &all, a);
    files.push((
        "seen/build.gradle".into(),
        "apply plugin: 'maven-publish'".into(),
    ));
    files[0].1.push_str("include 'seen'\n");
    let out = read(&files);
    let open = |name: &str| {
        let path = if name == "g:c" { ":a:c" } else { &name[1..] };
        let note = crate::model::publish_unknown::note(path);
        has_diag(&out, DiagCode::UnevaluatedExpression, &note)
    };
    let mut all: Vec<String> = pubs(&out)
        .into_iter()
        .map(|(name, ..)| format!("{name}{}", if open(&name) { "?" } else { "" }))
        .filter(|n| !n.starts_with("g:seen"))
        .collect();
    all.sort();
    all.join(" ")
}

#[test]
fn a_plugin_that_publishes_is_found_in_each_way_to_apply_it() {
    const M: &str = "'maven-publish'";
    for (root, a, want) in [
        ("", "pluginManager.apply(#)", "g:a"),
        ("", "project.pluginManager.apply #", "g:a"),
        ("", "project.apply plugin: #", "g:a"),
        ("", "plugins.apply(MavenPublishPlugin)", "g:a"),
        ("", "apply plugin: MavenPublishPlugin", "g:a"),
        ("subprojects { pluginManager.apply(#) }", "", "g:a g:b g:c"),
        ("project(':a') { apply plugin: # }", "", "g:a"),
        ("project(':a').pluginManager.apply(#)", "", "g:a"),
        ("project(':a').publishing { }", "", "g:a"),
        ("project(':a') { publishing { } }", "", "g:a"),
        (
            "configure([project(':a'), project(':b')]) { apply plugin: # }",
            "",
            "g:a g:b",
        ),
        (
            "subprojects.findAll { it.name != 'b' }.each { it.pluginManager.apply(#) }",
            "",
            "g:a g:c",
        ),
        // Those below `:a`, which does not publish itself.
        ("", "subprojects { apply plugin: # }", "g:c"),
        ("", "allprojects { apply plugin: # }", "g:a g:c"),
        ("", "project(':b') { publishing { } }", "g:b"),
        // It can be any.
        ("project(\":$x\") { apply plugin: # }", "", "g:a? g:b? g:c?"),
        ("", "", ""),
        ("things.apply(#)", "", ""),
    ] {
        let [root, a] = [root, a].map(|s| s.replace('#', M));
        assert_eq!(published(&root, &a), want, "{root} {a}");
    }
}

/// A project that the settings give another name is meant by that.
#[test]
fn a_project_is_found_by_its_new_name() {
    let run = |more: &str, root: &str| {
        let out = read(&build(false, more, &root.replace('D', D), ""));
        rows(&out)
    };
    let named = "project(':a').name = 'n'";
    assert_eq!(run(named, "project(':n') { D }"), "a");
    assert_eq!(run(named, "configure(project(':n')) { D }"), "a");
    assert_eq!(run(named, "project(':n') { subprojects { D } }"), "a/c");
    assert_eq!(run(named, "project(':a:c') { D }"), "a/c");
    // With names that are not known it can be any of them, but for the root.
    let by_loop = "rootProject.children.each { it.name = 'x-' + it.name }";
    assert_eq!(run(by_loop, "project(':n') { D }"), ".?");
    assert_eq!(run(by_loop, "project(':a') { D }"), ".?");
    assert_eq!(run(by_loop, "project(':') { D }"), ".");
    // Nor with folders that are not known.
    let moves = "for (n in all) { project(n).projectDir = file(n) }";
    assert_eq!(run(moves, "project(':a') { D }"), ".?");
    // It is none of them when they have no script.
    for path in ["':n'", "\":n_$x\""] {
        let root = format!("project({path}) {{ {D} }}");
        let mut files = build(false, by_loop, &root, "");
        files.retain(|(p, _)| !p.contains('/'));
        assert_eq!(rows(&read(&files)), ".", "{path}");
    }
}

/// A script that the settings apply can give projects other names.
#[test]
fn names_that_an_applied_script_gives_are_not_known() {
    let run = |apply: &str, script: &str| {
        let filter = "allprojects { group = 'g' }\nconfigure(subprojects.findAll { it.name != 'n' }) { D }\nproject(':a') { apply plugin: 'maven-publish' }";
        let mut files = build(false, apply, &filter.replace('D', D), "");
        files.push(("names.gradle".into(), script.into()));
        let out = read(&files);
        let computed = crate::model::computed_name::PREFIX;
        let certain = !has_diag(&out, DiagCode::UnevaluatedExpression, computed);
        (rows(&out), certain)
    };
    let from = "apply from: 'names.gradle'";
    let want = |rows: &str, certain| (rows.to_string(), certain);
    assert_eq!(
        run(from, "project(':a').name = 'n'\n"),
        want("a/c? a? b?", false)
    );
    assert_eq!(run(from, "println 'x'\n"), want("a a/c b", true));
    assert_eq!(run("", "project(':a').name = 'n'\n"), want("a a/c b", true));
}

/// `buildSrc` is a build of its own, also without settings.
#[test]
fn a_block_for_all_projects_is_not_for_those_of_the_build_logic() {
    for root in [
        "subprojects { D }",
        "allprojects { D }",
        "configure(subprojects) { D }",
    ] {
        let mut files = build(false, "", &root.replace('D', D), "");
        files.push(("buildSrc/build.gradle".into(), String::new()));
        files.push(("buildSrc/x/build.gradle".into(), String::new()));
        let of = rows(&read(&files));
        assert!(of.ends_with("a a/c b"), "{root}: {of}");
    }
}

/// What a filter goes by is not known of a root project that the settings do
/// not name.
#[test]
fn a_filter_by_the_name_is_open_for_a_root_without_a_name() {
    let kt = "val no = \"x\"\nval not = setOf(\"x\")\n";
    for (test, sure) in [
        ("it.name != \"x\"", false),
        ("it.name != no", false),
        ("it.name !in not", false),
        ("!not.contains(it.name)", false),
    ] {
        for name in ["", "rootProject.name = \"r\"\n"] {
            let root = format!("configure(allprojects.filter {{ {test} }}) {{ {KD} }}");
            let settings = format!("{name}include(\"a\")\n");
            let out = run(&[
                ("settings.gradle.kts", &settings),
                ("build.gradle.kts", &root),
                ("a/build.gradle.kts", "\n"),
                ("buildSrc/src/main/kotlin/N.kt", kt),
            ]);
            let sure = sure || !name.is_empty();
            assert_eq!(
                rows(&out),
                if sure { ". a" } else { ".? a" },
                "{name}{test}"
            );
        }
    }
}

/// A block of the settings for the root project gives no other one a name.
#[test]
fn the_name_of_the_root_is_no_name_of_a_project() {
    let filter = format!("configure(subprojects.filter {{ it.name != \"b\" }}) {{ {KD} }}");
    for (more, sure) in [
        ("with(rootProject) { name = \"r\" }", true),
        ("rootProject.apply { name = \"r\" }", true),
        ("with(project(\":a\")) { name = \"b\" }", false),
    ] {
        let want = if sure { "a a/c" } else { "a/c? a? b?" };
        assert_eq!(rows(&read(&build(true, more, &filter, ""))), want, "{more}");
    }
}

/// More rows for other projects than are kept are told.
#[test]
fn rows_for_other_projects_have_a_cap_that_is_told() {
    let n = 460usize;
    let mut files = vec![(
        "settings.gradle".to_string(),
        (0..n)
            .map(|i| format!("include 'p{i}'\n"))
            .collect::<String>(),
    )];
    files.push(("build.gradle".into(), String::new()));
    let own = format!("rootProject.subprojects {{ {D} }}");
    files.extend((0..n).map(|i| (format!("p{i}/build.gradle"), own.clone())));
    let out = read(&files);
    let capped = |d: &&crate::model::Diagnostic| d.code == DiagCode::CountCap;
    let told = out.diagnostics.iter().filter(capped).count();
    assert!(told > 0 && told <= n, "{told}");
    // One of its own for each, and the others.
    let most = crate::jvm::gradle::MAX_FAR + n;
    assert_eq!(out.dependencies.len(), most);
}

/// A root script stands for the projects that have none, also for what it
/// publishes of them.
#[test]
fn a_script_publishes_for_projects_without_one() {
    let run = |more: &[(&str, &str)]| {
        let mut spec = vec![
            ("settings.gradle", "rootProject.name = 'r'\ninclude 'a'\n"),
            (
                "build.gradle",
                "allprojects { group = 'g' }\nsubprojects { apply plugin: 'maven-publish' }\n",
            ),
        ];
        spec.extend(more);
        let all = pubs(&run(&spec));
        all.into_iter().map(|p| p.0).collect::<Vec<_>>()
    };
    assert_eq!(run(&[]), ["g:r"]);
    assert_eq!(run(&[("a/build.gradle", "")]), ["g:a"]);
}
