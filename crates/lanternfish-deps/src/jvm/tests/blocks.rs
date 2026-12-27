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
        (
            "configure([rootProject, project(\":a$x\")]) { D }",
            ".? a/c? a? b?",
        ),
        (
            "configure(allprojects + project(\":a$x\")) { D }",
            ".? a/c? a? b?",
        ),
        (
            "configure([project(':a')] + subprojects.findAll { q }) { D }",
            ".? a a/c? b?",
        ),
        (
            "configure([project(':b')] + subprojects - project(':b')) { D }",
            ".? a/c? a? b?",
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
        ("project(\":$x\") { D }", ".? a/c? a? b?"),
        ("def p = project(':a')\np.D", "a"),
        ("childProjects.a.D", "a"),
        ("subprojects.each { it.parent.D }", ".? a/c? a? b?"),
        ("gradle.afterProject { p -> p.D }", ".? a/c? a? b?"),
        ("configure(x) { D }", ".? a/c? a? b?"),
        ("configure([project(':a'), x]) { D }", ".? a/c? a? b?"),
        (
            "configure(subprojects + project(':a') - project(':b')) { D }",
            ".? a/c? a? b?",
        ),
        ("project(\":a$x\") { D }", ".? a/c? a? b?"),
        ("project(\":a:${x.y}\") { D }", ".? a/c? a? b?"),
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
        ("findProject(\":a\")?.D", "a?"),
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
        ("project(':gone') { D }", None),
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
    // The script in `a` can be that of `:b`. Whichever has it, it is run.
    let gated = "if (q) { project(':b').projectDir = file('a') }";
    assert_eq!(of(gated), ("a/c".to_string(), true));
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
    assert_eq!(run(named, "project(':n') { subprojects { D } }"), ".? a/c");
    assert_eq!(run(named, "project(':a:c') { D }"), "a/c");
    // With names that are not known it can be any of them, but for the root.
    let by_loop = "rootProject.children.each { it.name = 'x-' + it.name }";
    assert_eq!(run(by_loop, "project(':n') { D }"), ".?");
    assert_eq!(run(by_loop, "project(':a') { D }"), ".?");
    assert_eq!(run(by_loop, "project(':') { D }"), ".");
    // Nor with folders that are not known.
    let moves = "for (n in all) { project(n).projectDir = file(n) }";
    assert_eq!(run(moves, "project(':a') { D }"), "a/c? a? b?");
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
    // With one of its own for each at most.
    let kept = crate::jvm::gradle::MAX_FAR;
    let has = out.dependencies.len();
    assert!((kept..=kept + n).contains(&has), "{has}");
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
// Which projects a block for several of them is for, as Gradle 7.6, 8.14 and
// 9.2 have it: by lists, conditions, and what leaves the block early. `?` is
// for one that may have the dependency.

/// The projects that a script of the root gives `g:c`; `@D@` is the block with
/// the dependency.
pub(super) fn gives(kotlin: bool, root: &str) -> String {
    let (ext, call) = match kotlin {
        true => (".kts", "\"implementation\"(\"g:c:1.4\")"),
        false => ("", "implementation 'g:c:1.4'"),
    };
    let root = root.replace("@D@", &format!("dependencies {{ {call} }}"));
    let name = |dir: &str| format!("{dir}build.gradle{ext}");
    let settings = format!("settings.gradle{ext}");
    let own = ["a/", "b/", "c-bom/"].map(name);
    // What waits for the plugin is run.
    let java = "plugins { id(\"java\") }\n";
    let mut files = vec![
        (settings.as_str(), "include(\"a\", \"b\", \"c-bom\")\n"),
        (own[0].as_str(), java),
        (own[1].as_str(), java),
        (own[2].as_str(), java),
    ];
    let script = name("");
    files.push((&script, &root));
    let mut rows = rows_of_c(&files);
    for row in &mut rows {
        let maybe = if row.ends_with('?') { "?" } else { "" };
        let dir = row.split_once('/').map_or("root", |(dir, _)| dir);
        *row = format!("{dir}{maybe}");
    }
    rows.sort();
    rows.join(" ")
}

pub(super) fn check(kotlin: bool, cases: &[(&str, &str)]) {
    let mut bad = Vec::new();
    for (root, want) in cases {
        let is = gives(kotlin, root);
        if is != *want {
            bad.push(format!("{root}\n  is   {is}\n  want {want}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// The same in `subprojects { }`.
pub(super) fn check_each(kotlin: bool, cases: &[(&str, &str)]) {
    let all: Vec<String> = (cases.iter())
        .map(|(block, _)| format!("subprojects {{ {block} }}"))
        .collect();
    let all: Vec<(&str, &str)> = (all.iter().zip(cases))
        .map(|(root, (_, want))| (root.as_str(), *want))
        .collect();
    check(kotlin, &all);
}

/// Lists of projects and of their paths, in variables too.
#[test]
fn lists_of_projects_are_followed() {
    check(
        false,
        &[
            (
                "ext.core = subprojects.findAll { it.name != 'c-bom' }\nconfigure(core) { @D@ }",
                "a b",
            ),
            (
                "ext { core = subprojects.findAll { p -> !p.name.endsWith('-bom') } }\nconfigure(project.core) { @D@ }",
                "a b",
            ),
            (
                "def core = subprojects.findAll { it.name != 'c-bom' }\nconfigure(core) { @D@ }",
                "a b",
            ),
            (
                "def core = subprojects.findAll { it.name != 'c-bom' }\ncore.each { it.dependencies { implementation 'g:c:1.4' } }",
                "a b",
            ),
            (
                "ext.core = subprojects.findAll { it.name != 'c-bom' }\next.core = subprojects.findAll { it.name == 'c-bom' }\nconfigure(core) { @D@ }",
                "a? b? c-bom? root?",
            ),
            (
                "ext.core = subprojects.findAll { it.file('src').exists() }\nconfigure(core) { @D@ }",
                "a? b? c-bom?",
            ),
            (
                "def core = x()\nconfigure(core) { @D@ }\ndef x() { [project(':a')] }",
                "a? b? c-bom? root?",
            ),
            ("[':a'].each { project(it) { @D@ } }", "a"),
            ("[':a', ':b'].each { p -> project(p) { @D@ } }", "a b"),
            ("['a', 'b'].each { n -> project(\":$n\") { @D@ } }", "a b"),
            ("['a', 'b'].each { n -> project(':' + n) { @D@ } }", "a b"),
            ("def all = [':a']\nall.each { project(it) { @D@ } }", "a"),
            (
                "ext.all = ['a']\nall.each { project(\":$it\") { @D@ } }",
                "a",
            ),
            (
                "def all = [':a']\nall << ':b'\nall.each { project(it) { @D@ } }",
                "a? b? c-bom? root?",
            ),
            ("for (n in [':a', ':b']) { project(n) { @D@ } }", "a b"),
            (
                "[':a'].collect { project(it) }.each { it.dependencies { implementation 'g:c:1.4' } }",
                "a? b? c-bom? root?",
            ),
            ("configure([project(':a'), project(':b')]) { @D@ }", "a b"),
            ("configure([project(':a')] + project(':b')) { @D@ }", "a b"),
            ("configure(subprojects - project(':c-bom')) { @D@ }", "a b"),
            ("configure(allprojects - rootProject) { @D@ }", "a b c-bom"),
            (
                "configure(subprojects - [project(':a'), project(':b')]) { @D@ }",
                "c-bom",
            ),
            (
                "def bom = project(':c-bom')\nconfigure(subprojects - bom) { @D@ }",
                "a b",
            ),
            (
                "def bom = project(':c-bom')\nconfigure(subprojects.findAll { it != bom }) { @D@ }",
                "a? b? c-bom?",
            ),
            (
                "def l = []\nl << project(':a')\nconfigure(l) { @D@ }",
                "a? b? c-bom? root?",
            ),
            (
                "ext.names = ['a', 'b']\nconfigure(subprojects.findAll { it.name in names }) { @D@ }",
                "a b",
            ),
            (
                "def names = ['a', 'b']\nconfigure(subprojects.findAll { names.contains(it.name) }) { @D@ }",
                "a b",
            ),
            (
                "configure(subprojects.findAll { it.childProjects.isEmpty() }) { @D@ }",
                "a? b? c-bom?",
            ),
            (
                "configure(subprojects.grep { it.name == 'a' }) { @D@ }",
                "a",
            ),
            (
                "ext.deps = { @D@ }\nconfigure(subprojects.findAll { it.name == 'a' }, deps)",
                "a? b? c-bom? root?",
            ),
            (
                "ext.f = { p -> p.dependencies { implementation 'g:c:1.4' } }\nf(project(':a'))",
                "a? b? c-bom? root?",
            ),
            (
                "def f(p) { if (p.name == 'a') return\n p.dependencies { implementation 'g:c:1.4' } }\nsubprojects { f(it) }",
                "a? b? c-bom? root?",
            ),
            (
                "if (findProject(':a') != null) { project(':a') { @D@ } }",
                "a",
            ),
            (
                "if (findProject(':no') != null) { project(':no') { @D@ } }",
                "root?",
            ),
            (
                "subprojects.each { if (it.plugins.hasPlugin('war')) { it.dependencies { implementation 'g:c:1.4' } } }",
                "a? b? c-bom?",
            ),
            (
                "subprojects { p -> if (p.plugins.hasPlugin('war')) { @D@ } }",
                "a? b? c-bom?",
            ),
            (
                "subprojects { p -> if (p.name == 'a') { p.dependencies { implementation 'g:c:1.4' } } }",
                "a",
            ),
            (
                "subprojects { p -> p.dependencies { if (p.name != 'a') { implementation 'g:c:1.4' } } }",
                "b c-bom",
            ),
            (
                "subprojects { p -> [1].each { if (p.name == 'a') return }\n @D@ }",
                "a b c-bom",
            ),
            (
                "subprojects { p -> [1].each { if (p.name == 'a') return\n p.dependencies { implementation 'g:c:1.4' } } }",
                "b c-bom",
            ),
            (
                "allprojects { if (it == rootProject) return\n @D@ }",
                "a b c-bom",
            ),
            (
                "allprojects { if (it != rootProject) { @D@ } }",
                "a b c-bom",
            ),
            ("allprojects { p -> if (p == project(':a')) @D@ }", "a"),
            (
                "allprojects { if (parent == null) return\n @D@ }",
                "a? b? c-bom? root?",
            ),
            (
                "for (p in subprojects) { if (p.name == 'a') continue\n p.dependencies { implementation 'g:c:1.4' } }",
                "b c-bom",
            ),
            (
                "for (p in subprojects) { if (p.name == 'b') break\n p.dependencies { implementation 'g:c:1.4' } }",
                "a? b? c-bom?",
            ),
            (
                "configure(subprojects) { if (name == 'a') return\n @D@ }",
                "b c-bom",
            ),
            (
                "configure([project(':a'), project(':b')]) { if (name == 'a') { return }\n @D@ }",
                "b",
            ),
            (
                "subprojects { p -> subprojects { q -> }\n if (p.name == 'a') return\n @D@ }",
                "b c-bom",
            ),
            (
                "subprojects { p -> project(':a') { if (p.name == 'b') { @D@ } } }",
                "a",
            ),
            (
                "subprojects { if (name == 'a') return }\nsubprojects { @D@ }",
                "a b c-bom",
            ),
            (
                "subprojects { p -> if (p.name == 'x0') { } else if (p.name == 'x1') { } else if (p.name == 'x2') { } else if (p.name == 'x3') { } else if (p.name == 'x4') { } else if (p.name == 'x5') { } else if (p.name == 'x6') { } else if (p.name == 'x7') { } else if (p.name == 'x8') { } else if (p.name == 'x9') { } else if (p.name == 'x10') { } else if (p.name == 'x11') { } else if (p.name == 'x12') { } else if (p.name == 'x13') { } else if (p.name == 'x14') { } else if (p.name == 'x15') { } else if (p.name == 'x16') { } else if (p.name == 'x17') { } else if (p.name == 'x18') { } else if (p.name == 'x19') { } else if (p.name == 'x20') { } else if (p.name == 'x21') { } else if (p.name == 'x22') { } else if (p.name == 'x23') { } else if (p.name == 'x24') { } else if (p.name == 'x25') { } else if (p.name == 'x26') { } else if (p.name == 'x27') { } else if (p.name == 'x28') { } else if (p.name == 'x29') { } else if (p.name == 'x30') { } else if (p.name == 'x31') { } else if (p.name == 'x32') { } else if (p.name == 'x33') { } else if (p.name == 'x34') { } else if (p.name == 'x35') { } else if (p.name == 'x36') { } else if (p.name == 'x37') { } else if (p.name == 'x38') { } else if (p.name == 'x39') { } else { p.dependencies { implementation 'g:c:1.4' } } }",
                "a? b? c-bom?",
            ),
            (
                "subprojects { p -> if (p.name == 'a') return\n if (it2(p)) return\n p.dependencies { implementation 'g:c:1.4' } }\ndef it2(p) { p.name == 'b' }",
                "b? c-bom?",
            ),
            (
                "subprojects.each { p -> switch (p.name) { case 'c-bom': if (p.name.size() > 3) break\n p.dependencies { implementation 'g:c:1.4' } } }",
                "c-bom?",
            ),
            (
                "subprojects { p -> if (p.name == 'a') return\n if (name == 'b') return\n p.dependencies { implementation 'g:c:1.4' } }",
                "c-bom",
            ),
        ],
    );
}

/// The same in Kotlin.
#[test]
fn lists_of_projects_are_followed_in_kotlin() {
    check(
        true,
        &[
            (
                "val core by extra(subprojects.filter { it.name != \"c-bom\" })\nconfigure(core) { @D@ }",
                "a b",
            ),
            (
                "val core = subprojects.filter { it.name != \"c-bom\" }\nconfigure(core) { @D@ }",
                "a b",
            ),
            (
                "val core = subprojects.filterNot { it.name == \"c-bom\" }\nconfigure(core) { @D@ }",
                "a b",
            ),
            (
                "extra[\"core\"] = subprojects.filter { it.name != \"c-bom\" }\n@Suppress(\"UNCHECKED_CAST\")\nconfigure(extra[\"core\"] as Iterable<Project>) { @D@ }",
                "a b",
            ),
            (
                "listOf(\":a\", \":b\").forEach { project(it) { @D@ } }",
                "a b",
            ),
            (
                "listOf(\"a\").forEach { n -> project(\":$n\") { @D@ } }",
                "a",
            ),
            ("for (n in listOf(\":a\")) { project(n) { @D@ } }", "a"),
            (
                "val all = listOf(\":a\")\nall.forEach { project(it) { @D@ } }",
                "a",
            ),
            (
                "configure(subprojects - project(\":c-bom\")) { @D@ }",
                "a b",
            ),
            (
                "configure(listOf(project(\":a\"), project(\":b\"))) { @D@ }",
                "a b",
            ),
            (
                "configure(subprojects.filter { it.file(\"no\").exists() }) { @D@ }",
                "a? b? c-bom?",
            ),
            (
                "fun Project.addC() { @D@ }\nproject(\":a\").addC()",
                "a? b? c-bom? root?",
            ),
            (
                "fun Project.addC() { if (name == \"a\") return\n @D@ }\nsubprojects { addC() }",
                "a? b? c-bom? root?",
            ),
            (
                "val names = setOf(\"a\")\nsubprojects { if (name !in names) { @D@ } }",
                "b c-bom",
            ),
            (
                "val names = setOf(\"a\")\nconfigure(subprojects.filter { it.name in names }) { @D@ }",
                "a",
            ),
            (
                "subprojects.forEach { p -> if (p.name == \"a\") return@forEach\n p.dependencies { \"implementation\"(\"g:c:1.4\") } }",
                "b c-bom",
            ),
            (
                "if (findProject(\":no\") != null) { project(\":no\") { @D@ } }",
                "root?",
            ),
        ],
    );
}

/// `if` and `else`, also in one another.
#[test]
fn a_condition_is_for_the_projects_that_meet_it() {
    check_each(
        false,
        &[
            ("if (it.name == 'a') { @D@ }", "a"),
            ("if (it.name == 'a') @D@", "a"),
            ("if (it.name == 'a') println 'x' else @D@", "b c-bom"),
            ("if (it.name == 'a') { } else { @D@ }", "b c-bom"),
            (
                "if (it.name == 'a') { } else if (it.name == 'b') { @D@ }",
                "b",
            ),
            (
                "if (it.name == 'a') { } else if (it.name == 'b') { } else { @D@ }",
                "c-bom",
            ),
            (
                "if (it.name == 'a') { } else { if (it.name == 'b') { @D@ } }",
                "b",
            ),
            (
                "if (it.name != 'a') { if (project.name == 'b') { @D@ } }",
                "b",
            ),
            ("if (it.name != 'a') { if (project.path == ':b') @D@ }", "b"),
            (
                "if (it.name != 'a') { if (it.plugins.hasPlugin('war')) { } else { @D@ } }",
                "b? c-bom?",
            ),
            ("if (it.plugins.hasPlugin('war')) { @D@ }", "a? b? c-bom?"),
            ("if (plugins.hasPlugin('war')) { @D@ }", "a? b? c-bom?"),
            (
                "if (project.plugins.hasPlugin('war')) { @D@ }",
                "a? b? c-bom?",
            ),
            (
                "if (pluginManager.hasPlugin('java')) { @D@ }",
                "a? b? c-bom?",
            ),
            ("if (!it.plugins.hasPlugin('war')) { @D@ }", "a? b? c-bom?"),
            (
                "dependencies { if (project.name == 'a') implementation 'g:c:1.4' }",
                "a",
            ),
            (
                "dependencies { if (project.name == 'a') implementation 'g:c:1.4' else implementation 'g:d:1.4' }",
                "a",
            ),
            ("def is = name == 'a'\n if (is) { @D@ }", "a"),
            (
                "def is = name == 'a'\n is = true\n if (is) { @D@ }",
                "a? b? c-bom?",
            ),
            (
                "def is = plugins.hasPlugin('war')\n if (!is) { @D@ }",
                "a? b? c-bom?",
            ),
            ("if (it == project(':a')) { @D@ }", "a"),
            ("if (it != project(':a')) { @D@ }", "b c-bom"),
            ("if (it in [project(':a'), project(':b')]) { @D@ }", "a b"),
            ("if (it.name == 'a' || it.name == 'b') { @D@ }", "a b"),
            ("if (it.name == 'a' && it.path == ':b') { @D@ }", "root?"),
            ("if (!(it.name == 'a')) { @D@ }", "b c-bom"),
            ("if (it.name.contains('-')) { @D@ }", "c-bom"),
            (
                "if (it.name == 'a' || it.file('no').exists()) { @D@ }",
                "a b? c-bom?",
            ),
            (
                "if (it.name == 'a' && it.file('no').exists()) { @D@ }",
                "a?",
            ),
            (
                "if (JavaVersion.current().isJava8Compatible()) { @D@ }",
                "a b c-bom",
            ),
            (
                "if (name == 'x0') { } else if (name == 'x1') { } else if (name == 'x2') { } else if (name == 'x3') { } else if (name == 'x4') { } else if (name == 'x5') { } else if (name == 'x6') { } else if (name == 'x7') { } else if (name == 'x8') { } else if (name == 'x9') { } else if (name == 'x10') { } else if (name == 'x11') { } else if (name == 'x12') { } else if (name == 'x13') { } else if (name == 'x14') { } else if (name == 'x15') { } else if (name == 'x16') { } else if (name == 'x17') { } else if (name == 'x18') { } else if (name == 'x19') { } else if (name == 'x20') { } else if (name == 'x21') { } else if (name == 'x22') { } else if (name == 'x23') { } else if (name == 'x24') { } else if (name == 'x25') { } else if (name == 'x26') { } else if (name == 'x27') { } else if (name == 'x28') { } else if (name == 'x29') { } else if (name == 'x30') { } else if (name == 'x31') { } else if (name == 'x32') { } else if (name == 'x33') { } else if (name == 'x34') { } else if (name == 'x35') { } else if (name == 'x36') { } else if (name == 'x37') { } else if (name == 'x38') { } else if (name == 'x39') { } else { @D@ }",
                "a? b? c-bom?",
            ),
            ("\n @D@", "a b c-bom"),
        ],
    );
}

/// `return`, `break` and `continue`, and `switch`.
#[test]
fn what_leaves_the_block_leaves_out_the_rest() {
    check_each(
        false,
        &[
            ("if (it.name == 'c-bom') return\n @D@", "a b"),
            ("if (it.name == 'c-bom') { return }\n @D@", "a b"),
            (
                "if (it.name != 'c-bom') { return } else { println 'x' }\n @D@",
                "c-bom",
            ),
            ("if (it.name == 'c-bom') { } else { return }\n @D@", "c-bom"),
            (
                "if (it.name.startsWith('c')) return\n @D@\n if (it.name == 'a') return\n dependencies { implementation 'g:d:1.4' }",
                "a b",
            ),
            (
                "if (it.plugins.hasPlugin('war')) { return }\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (it.name in ['a', 'b']) { if (it.name == 'a') return\n }\n @D@",
                "b c-bom",
            ),
            (
                "if (it.name == 'a') { if (true) { return } }\n @D@",
                "b c-bom",
            ),
            (
                "if (it.name == 'a') { [1].each { return } }\n @D@",
                "a b c-bom",
            ),
            ("[1].each { if (name == 'a') return }\n @D@", "a b c-bom"),
            ("if (System.getenv('NO_X')) return\n @D@", "a b c-bom"),
            ("return\n @D@", ""),
            ("@D@\n return", "a b c-bom"),
            (
                "afterEvaluate { if (it.name == 'a') return\n @D@ }",
                "b c-bom",
            ),
            (
                "afterEvaluate { if (project.name == 'a') { return } }\n @D@",
                "a b c-bom",
            ),
            (
                "switch (name) { case 'a': @D@; break\n case 'b': break\n default: break }",
                "a",
            ),
            (
                "switch (it.name) { case 'a': println 'x'\n case 'b': @D@; break\n default: println 'y' }",
                "a b",
            ),
            ("switch (it.name) { case ['a', 'b']: @D@; break }", "a b"),
            (
                "switch (it.name) { case 'a': break\n default: @D@ }",
                "b c-bom",
            ),
            (
                "switch (it.name) { case 'a': if (file('no').exists()) break\n case 'b': @D@ }",
                "a? b",
            ),
            (
                "switch (it.name) { case 'a': return\n case 'b': if (it.path == ':b') break\n }\n @D@",
                "a? b c-bom",
            ),
            (
                "switch (it.name) { case 'a': case 'b': return }\n @D@",
                "a? b? c-bom",
            ),
            ("switch (it.name) { case ~/a.*/: @D@ }", "a? b? c-bom?"),
            ("switch (true) { case it.name == 'a': @D@ }", "a? b? c-bom?"),
            (
                "switch (project.group) { case 'x': @D@; break\n default: println 'x' }",
                "a? b? c-bom?",
            ),
            ("def is = name == 'a'\n if (!is) return\n @D@", "a"),
            ("if (it == rootProject) return\n @D@", "a b c-bom"),
            ("if (it.hasProperty('nope')) return\n @D@", "a b c-bom"),
            (
                "while (true) { if (it.name == 'a') break; @D@; break }",
                "a? b? c-bom?",
            ),
            (
                "for (x in [1]) { if (name == 'a') continue\n dependencies { implementation 'g:c:1.4' } }",
                "b c-bom",
            ),
            (
                "for (x in [1]) { if (name == 'a') break\n dependencies { implementation 'g:c:1.4' } }",
                "a? b? c-bom?",
            ),
            (
                "try { if (name == 'a') return\n @D@ } finally { println 'x' }",
                "a? b c-bom",
            ),
            (
                "switch (it.name) { case 'a': if (name.size() > 3) break\n @D@ }",
                "a?",
            ),
            (
                "switch (it.name) { case 'a': if (path == ':b') break\n @D@ }",
                "a",
            ),
            ("if (name == 'a') return\n @D@", "b c-bom"),
            ("if (name =~ 'o') return\n @D@", "a? b? c-bom?"),
            ("if (name ==~ /t.*/) { return }\n @D@", "a? b? c-bom?"),
            ("if (!(name in ['a'])) return\n @D@", "a"),
            ("if (name.size() == 3) return\n @D@", "a? b? c-bom?"),
            ("if (project.path[1] == 't') return\n @D@", "a? b? c-bom?"),
            (
                "switch (name) { case ~/o.*/: return }\n @D@",
                "a? b? c-bom?",
            ),
            (
                "switch (name) { case { it == 'a' }: return; break }\n @D@",
                "a? b? c-bom?",
            ),
            ("if (name == 'a') { } else return\n @D@", "a"),
            ("if (name <=> 'a') return\n @D@", "a? b? c-bom?"),
            ("if (name.equals('a')) return\n @D@", "b c-bom"),
            (
                "if (name.equalsIgnoreCase('ONE')) return\n @D@",
                "a? b? c-bom?",
            ),
            ("if (name.is('x')) return\n @D@", "a? b? c-bom?"),
            (
                "if (name.toUpperCase() == 'ONE') return\n @D@",
                "a? b? c-bom?",
            ),
            ("if (name - 'o' == 'ne') return\n @D@", "a? b? c-bom?"),
            ("if (\"$name\" == 'a') return\n @D@", "a? b? c-bom?"),
            (
                "if (project.name.hashCode() % 2) return\n @D@",
                "a? b? c-bom?",
            ),
            ("if (projectDir.name == 'a') return\n @D@", "a? b? c-bom?"),
            (
                "if (it.toString().contains('a')) return\n @D@",
                "a? b? c-bom?",
            ),
            ("if (depth > 0 && name == 'b') return\n @D@", "a b? c-bom"),
            (
                "if (rootProject.childProjects.one == it) return\n @D@",
                "a? b? c-bom?",
            ),
            ("if (it.is(findProject(':a'))) return\n @D@", "a? b? c-bom?"),
            (
                "if (name == 'a' ? true : false) return\n @D@",
                "a? b? c-bom?",
            ),
            ("if ([one: true][name]) return\n @D@", "a? b? c-bom?"),
            ("if (name.any { it == 'w' }) return\n @D@", "a? b? c-bom?"),
            ("if (name != 'a' && !(name == 'b')) return\n @D@", "a b"),
            (
                "if (name == 'a' ^ path == ':b') return\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (group.toString().endsWith('a')) return\n @D@",
                "a? b? c-bom?",
            ),
            (
                "try { if (name == 'a') return } finally { }\n @D@",
                "a? b c-bom",
            ),
            (
                "for (x in [1]) { if (name == 'a') return }\n @D@",
                "a? b c-bom",
            ),
            ("[1].each { if (name == 'a') return }\n @D@", "a b c-bom"),
            ("def nn = name; if (nn == 'a') return\n @D@", "b c-bom"),
            ("def nn = 'a'; if (name == nn) return\n @D@", "b c-bom"),
            (
                "def nn = name.take(1); if (nn == 'o') return\n @D@",
                "a? b? c-bom?",
            ),
            ("if (!name.startsWith('o')) return\n @D@", "root?"),
            (
                "if (name.startsWith('o') == false) return\n @D@",
                "a? b? c-bom?",
            ),
            ("if (name.startsWith('o', 1)) return\n @D@", "a? b? c-bom?"),
            ("if (name.indexOf('o') == 0) return\n @D@", "a? b? c-bom?"),
            (
                "if (name.contains('o') && name.length() > 3) return\n @D@",
                "a b c-bom?",
            ),
            (
                "while (true) { if (name == 'a') return; break }\n @D@",
                "a? b c-bom",
            ),
            ("with { if (name == 'a') return }\n @D@", "a b c-bom"),
            ("if (project == project(':a')) return\n @D@", "b c-bom"),
            (
                "if (project != findProject(':a')) return\n @D@",
                "a? b? c-bom?",
            ),
            ("if (parent != rootProject) return\n @D@", "a? b? c-bom?"),
            ("if (buildFile.exists()) return\n @D@", "a? b? c-bom?"),
            ("if (childProjects) return\n @D@", "a? b? c-bom?"),
            (
                "if (childProjects.size() == 0) return\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (name.tokenize('n').size() > 1) return\n @D@",
                "a? b? c-bom?",
            ),
            (
                "switch (it.name) { case 'c-bom': if (name.size() > 3) break\n @D@ }",
                "c-bom?",
            ),
            (
                "switch (it.name) { case 'c-bom': if (name.size() > 3) { break }\n @D@ }",
                "c-bom?",
            ),
            (
                "switch (it.name) { case 'c-bom': case 'a': if (name.size() > 3) break\n @D@; break\n default: dependencies { implementation 'g:d:1.4' } }",
                "a? c-bom?",
            ),
            (
                "switch (it.name) { case 'c-bom': if (name == 'c-bom') break\n @D@ }",
                "root?",
            ),
            (
                "switch (it.name) { case 'a': if (name == 'x') return\n @D@; break\n case 'c-bom': if (it.path == ':c-bom') break\n @D@ }",
                "a root?",
            ),
            (
                "switch (it.name) { case 'b': if (name.size() < 3) break\n case 'c-bom': @D@ }",
                "b? c-bom",
            ),
            (
                "if (name == 'x') return\n switch (it.name) { case 'c-bom': if (name.size() > 3) break\n @D@ }",
                "c-bom?",
            ),
            (
                "if (name == 'a') return\n if (name == 'b') return\n @D@",
                "c-bom",
            ),
            (
                "if (name == 'a') return\n if (plugins.hasPlugin('war')) return\n if (name == 'b') return\n @D@",
                "c-bom?",
            ),
        ],
    );
}

/// The same in Kotlin, with `when`.
#[test]
fn conditions_and_when_are_read_in_kotlin() {
    check_each(
        true,
        &[
            (
                "listOf(1).forEach { if (name == \"a\") return@subprojects }\n @D@",
                "b c-bom",
            ),
            (
                "listOf(1).forEach { if (name == \"a\") return@forEach }\n @D@",
                "a b c-bom",
            ),
            ("if (name == \"c-bom\") return@subprojects\n @D@", "a b"),
            ("if (name == \"a\") { @D@ }", "a"),
            ("if (name == \"a\") { } else @D@", "b c-bom"),
            ("if (name != \"a\") { if (path == \":b\") { @D@ } }", "b"),
            (
                "if (name == \"a\") { } else { if (name == \"b\") { @D@ } }",
                "b",
            ),
            ("if (plugins.hasPlugin(\"war\")) { @D@ }", "a? b? c-bom?"),
            (
                "if (project.plugins.hasPlugin(\"war\")) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            ("when (name) { \"a\" -> { @D@ }\n else -> { } }", "a"),
            ("when (name) { \"a\", \"b\" -> { @D@ } }", "a b"),
            (
                "when (name) { \"a\" -> { }\n \"b\" -> @D@\n else -> println(\"x\") }",
                "b",
            ),
            ("when (name) { in listOf(\"a\", \"b\") -> { @D@ } }", "a b"),
            (
                "when (name) { !in listOf(\"a\", \"b\") -> { @D@ } }",
                "c-bom",
            ),
            (
                "when { name == \"a\" -> { }\n name.startsWith(\"c\") -> { }\n else -> @D@ }",
                "b",
            ),
            (
                "when { name == \"a\" -> return@subprojects }\n @D@",
                "b c-bom",
            ),
            (
                "when (name) { \"a\" -> return@subprojects\n else -> { } }\n @D@",
                "b c-bom",
            ),
            (
                "when { file(\"no\").exists() -> { @D@ }\n else -> { } }",
                "a? b? c-bom?",
            ),
            (
                "when { file(\"no\").exists() -> { }\n else -> { @D@ } }",
                "a? b? c-bom?",
            ),
            (
                "when (val n = name) { \"a\" -> { @D@ }\n else -> println(n) }",
                "a? b? c-bom?",
            ),
            (
                "val isBom = name.endsWith(\"-bom\")\n if (!isBom) { @D@ }",
                "a b",
            ),
            (
                "val isBom by lazy { name.endsWith(\"-bom\") }\n if (!isBom) { @D@ }",
                "a? b? c-bom?",
            ),
            (
                "val n = name.takeIf { it == \"a\" } ?: return@subprojects\n println(n)\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (this == rootProject) return@subprojects\n @D@",
                "a b c-bom",
            ),
            (
                "afterEvaluate { if (name == \"a\") return@afterEvaluate\n @D@ }",
                "b c-bom",
            ),
            (
                "name.let { if (it == \"a\") return@subprojects }\n @D@",
                "a? b? c-bom?",
            ),
            ("if (name == \"a\") return@subprojects\n @D@", "b c-bom"),
            (
                "if (name.matches(Regex(\"o.*\"))) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            ("if (name !in listOf(\"a\")) return@subprojects\n @D@", "a"),
            (
                "if (name in setOf(\"a\", \"b\")) return@subprojects\n @D@",
                "c-bom",
            ),
            (
                "if (name.length == 3) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (path[1] == 't') return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "when (name) { \"a\" -> return@subprojects }\n @D@",
                "b c-bom",
            ),
            (
                "when { name == \"a\" -> return@subprojects }\n @D@",
                "b c-bom",
            ),
            (
                "when { name.startsWith(\"o\") -> return@subprojects; else -> { } }\n @D@",
                "a b c-bom",
            ),
            ("if (name == \"a\") { } else return@subprojects\n @D@", "a"),
            (
                "if (name.equals(\"ONE\", ignoreCase = true)) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (name.startsWith(\"O\", true)) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (name.uppercase() == \"ONE\") return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (name.removePrefix(\"o\") == \"ne\") return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (projectDir.name == \"a\") return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (this == rootProject.findProject(\":a\")) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (name == \"a\" && path != \":b\") return@subprojects\n @D@",
                "b c-bom",
            ),
            (
                "if ((name == \"a\") xor (path == \":b\")) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "val nn = name; if (nn == \"a\") return@subprojects\n @D@",
                "b c-bom",
            ),
            (
                "val nn = \"a\"; if (name == nn) return@subprojects\n @D@",
                "b c-bom",
            ),
            (
                "if (name.any { it == 'w' }) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (listOf(\"a\").any { it == name }) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (listOf(\"a\").contains(name)) return@subprojects\n @D@",
                "b c-bom",
            ),
            (
                "if (listOf(\"a\").none { it == name }) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (name.let { it == \"a\" }) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (name.startsWith(\"o\").not()) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "run { if (name == \"a\") return@subprojects }\n @D@",
                "a? b c-bom",
            ),
            ("run { if (name == \"a\") return@run }\n @D@", "a b c-bom"),
            (
                "listOf(1).forEach { if (name == \"a\") return@subprojects }\n @D@",
                "b c-bom",
            ),
            (
                "for (x in 1..1) { if (name == \"a\") break }\n @D@",
                "a b c-bom",
            ),
            (
                "if (childProjects.isEmpty()) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (parent != rootProject) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            (
                "if (buildFile.exists()) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
            ("if (name > \"p\") return@subprojects\n @D@", "a? b? c-bom?"),
            (
                "if (name.compareTo(\"p\") > 0) return@subprojects\n @D@",
                "a? b? c-bom?",
            ),
        ],
    );
}

/// A script that no project of the settings can have is of none, and what the
/// root says for all of them is not known to be for it. By Gradle 7.6, 8.14
/// and 9.2.
#[test]
fn a_script_that_is_left_over_has_nothing_for_certain() {
    let root = "subprojects { dependencies { api 'g:c:1' } }\n";
    let of = |settings: &str, more: &[&str]| {
        let mut files = vec![("settings.gradle", settings), ("build.gradle", root)];
        files.extend(more.iter().map(|path| (*path, "")));
        rows_of_c(&files)
    };
    let two = ["a/build.gradle", "old/build.gradle"];
    assert_eq!(
        of("include 'a'\n", &two),
        ["a/build.gradle", "old/build.gradle?"]
    );
    // It was the one of a project that is somewhere else.
    let moved = "include 'a', 'old'\nproject(':old').projectDir = file('new')\n";
    assert_eq!(
        of(
            moved,
            &["a/build.gradle", "old/build.gradle", "new/build.gradle"]
        ),
        ["a/build.gradle", "new/build.gradle", "old/build.gradle?"]
    );
    // One of these can be it, and settings without projects say nothing.
    assert_eq!(of("include 'a', x\n", &two), two);
    assert_eq!(of("\n", &two), two);
    // The project has another script, which is there.
    let named = "include 'a'\nproject(':a').buildFileName = 'a.gradle'\n";
    assert_eq!(of(named, &["a/a.gradle", "a/build.gradle"]), ["a/a.gradle"]);
}

/// A project that may not be there takes nothing for certain.
#[test]
fn what_is_for_a_project_that_may_be_missing_is_open() {
    let of = |settings: &str, root: &str, more: &[&str]| {
        let mut files = vec![("settings.gradle", settings), ("build.gradle", root)];
        files.extend(more.iter().map(|path| (*path, "")));
        rows_of_c(&files)
    };
    let dep = "dependencies { api 'g:c:1' }";
    let all = format!("subprojects {{ {dep} }}\n");
    let one = |name: &str| format!("project(':{name}') {{ {dep} }}\n");
    let guarded = |name: &str| format!("if (findProject(':{name}') != null) {{ {} }}\n", one(name));
    let a = ["a/build.gradle"];
    // `b` has no script, so its rows stand at the root.
    let both = ["a/build.gradle", "build.gradle"];
    assert_eq!(of("include 'a', 'b'\n", &all, &a), both);
    let perhaps = "include 'a'\nif (x) { include 'b' }\n";
    assert_eq!(of(perhaps, &all, &a), ["a/build.gradle", "build.gradle?"]);
    // What is said of it alone is as it is where it is there.
    assert_eq!(of(perhaps, &one("b"), &a), ["build.gradle"]);
    assert_eq!(of(perhaps, &guarded("b"), &a), ["build.gradle?"]);
    assert_eq!(of("include 'a'\n", &guarded("a"), &a), a);
    // It had this path once.
    let renamed = "include 'a', 'b'\nproject(':b').name = 'z'\n";
    assert_eq!(of(renamed, &guarded("b"), &a), ["build.gradle?"]);
    assert_eq!(of(renamed, &one("z"), &a), ["build.gradle"]);
    // Two projects have one folder, and one script.
    let shared = "include 'a', 'b'\nproject(':b').projectDir = file('a')\n";
    assert_eq!(
        of(shared, &one("b"), &a),
        ["a/build.gradle?", "build.gradle?"]
    );
    // One whose name is not known has its script all the same.
    let unnamed = "include 'a:b'\nproject(':a').children.each { it.name = 'k-b' }\nrootProject.children.find { it.name =~ 'z' }?.name = 'q'\n";
    let rows = of(unnamed, &all, &["a/build.gradle", "a/b/build.gradle"]);
    assert!(!rows.contains(&"build.gradle".to_string()), "{rows:?}");
    // The folder is one of two, or any.
    let two = ["w/build.gradle", "v/build.gradle", "a/build.gradle"];
    let either = "include 'a', 'b'\nproject(':b').projectDir = file(x ? 'w' : 'v')\n";
    assert_eq!(
        of(either, &one("b"), &two),
        ["build.gradle?", "v/build.gradle?", "w/build.gradle?"]
    );
    let any = "include 'a', 'b'\nproject(':b').projectDir = file(x)\n";
    let got = of(any, &one("b"), &two);
    let want = ["v/build.gradle?", "w/build.gradle?"];
    assert!(want.iter().all(|w| got.iter().any(|g| g == w)), "{got:?}");
}

/// Scripts with a name that is computed are read where they can be known, and
/// else it is said that they are not.
#[test]
fn a_script_whose_name_is_not_read_is_told() {
    let of = |settings: &str, script: &str| {
        let files = [
            ("settings.gradle", settings),
            ("build.gradle", ""),
            (script, "dependencies { api 'g:c:1' }\n"),
        ];
        let told = super::run(&files)
            .diagnostics
            .iter()
            .any(|d| d.message.contains("the name of the script of"));
        (rows_of_c(&files), told)
    };
    let none: Vec<String> = Vec::new();
    let recursive = "include 'a:b'\ndef all(p) { p.buildFileName = p.name + '.gradle'; p.children.each { all(it) } }\nrootProject.children.each { all(it) }\n";
    let row = vec!["a/b/b.gradle".to_string()];
    assert_eq!(of(recursive, "a/b/b.gradle"), (row, false));
    let computed = "include 'a'\nproject(':a').buildFileName = x + '.gradle'\n";
    assert_eq!(of(computed, "a/y.gradle"), (none.clone(), true));
    let unnamed =
        "include x\nrootProject.children.each { it.buildFileName = \"${it.name}.gradle\" }\n";
    assert_eq!(of(unnamed, "a/y.gradle"), (none.clone(), true));
    // In a folder that is not known the name of the script is enough.
    let anywhere = "include 'a'\nproject(':a').projectDir = file(x)\nproject(':a').buildFileName = 'y.gradle'\n";
    assert_eq!(of(anywhere, "v/y.gradle").0, ["v/y.gradle"]);
    let of_some = "include 'a'\nrootProject.children.findAll { it.name =~ 'a' }*.setBuildFileName('y.gradle')\n";
    assert!(of(of_some, "a/y.gradle").1);
    // There is no other script that could be it.
    assert!(!of(computed, "z/build.gradle").1);
}

/// The same in the script of a project, which has only that to go by. By Gradle
/// 7.6, 8.14 and 9.2.
#[test]
fn a_condition_in_the_script_of_a_project_is_for_that_one() {
    for (script, want) in [
        ("if (name == 'a') return\n@D@", "b"),
        ("if (project.name != 'a') { return }\n@D@", "a"),
        ("if (name == 'a') { @D@ }", "a"),
        ("if (name == 'a') println 'x' else @D@", "b"),
        ("if (plugins.hasPlugin('war')) return\n@D@", "a b"),
        ("def is = name == 'a'\nif (is) return\n@D@", "b"),
        ("[1].each { if (name == 'a') return }\n@D@", "a b"),
        (
            "switch (name) { case 'a': @D@; break\n default: println 'x' }",
            "a",
        ),
    ] {
        let script = script.replace("@D@", "dependencies { api 'g:c:1' }");
        let files = [
            ("settings.gradle", "include 'a', 'b'\n"),
            ("a/build.gradle", script.as_str()),
            ("b/build.gradle", script.as_str()),
        ];
        let rows = rows_of_c(&files);
        let rows: Vec<&str> = rows.iter().map(|row| &row[..1]).collect();
        assert_eq!(rows.join(" "), want, "{script}");
    }
}

/// `p` of a loop is told apart from the project around it.
#[test]
fn what_a_name_for_each_project_goes_by_is_for_that_one() {
    check(
        true,
        &[
            (
                "subprojects.forEach { p -> val n = p.name.takeIf { it == \"a\" } ?: return@forEach\n println(n)\n p.dependencies { \"implementation\"(\"g:c:1.4\") } }",
                "a? b? c-bom?",
            ),
            (
                "subprojects.forEach { p -> if (\"${p.name}-x\" == \"a-x\") { p.dependencies { \"implementation\"(\"g:c:1.4\") } } }",
                "a? b? c-bom?",
            ),
            (
                "val x = file(\"y\").name\nsubprojects { if (\"${x}-name\" == \"y-name\") { @D@ } }",
                "a b c-bom",
            ),
            (
                "val xs = listOf(project(\":a\"), project(\":b\"))\nsubprojects { if (this in xs) { @D@ } }",
                "a b",
            ),
        ],
    );
    check(
        false,
        &[
            (
                "ext.xs = [project(':a'), project(':b')]\nsubprojects { if (it in xs) { @D@ } }",
                "a b",
            ),
            (
                "def x = project(':a')\nsubprojects { if (it == x) { @D@ } }",
                "a",
            ),
            (
                "ext.xs = [project(':a'), project(':b')]\nsubprojects { if (it == xs) { @D@ } }",
                "a? b? c-bom?",
            ),
        ],
    );
}

/// What a script that is applied by path declares is no row, and that is said
/// at the script that applies it.
#[test]
fn a_script_that_is_applied_tells_of_its_dependencies() {
    let of = |applied: &str| {
        let files = [
            ("settings.gradle", "include 'a'\n"),
            ("a/build.gradle", "apply from: '../x.gradle'\n"),
            ("x.gradle", applied),
        ];
        let out = super::run(&files);
        assert!(rows_of_c(&files).is_empty());
        let told = |d: &&crate::model::Diagnostic| {
            d.message
                .contains("applies a script that declares dependencies")
        };
        out.diagnostics.iter().filter(told).count()
    };
    assert_eq!(of("dependencies { api 'g:c:1' }\n"), 1);
    assert_eq!(of("ext.x = 1\n"), 0);
}

/// Blocks, loops and functions in one another take no more time than their
/// length asks for.
#[test]
fn what_stands_in_one_another_is_read_in_time() {
    let many =
        |n: usize, open: &str, inner: &str| format!("{}{inner}{}", open.repeat(n), "}".repeat(n));
    let twice: String = (0..40)
        .map(|i| {
            format!(
                "def f{i}(x) {{ f{}(x + 'a'); f{}(x + 'b') }}\n",
                i + 1,
                i + 1
            )
        })
        .collect();
    let opens: String = (0..5000)
        .map(|i| format!("z{i}(settings)\nproject(':a').name = 'q{i}'\n"))
        .collect();
    let returns: String = (0..5000)
        .map(|i| format!("if (name == 'x{i}') return\n"))
        .collect();
    let dep = "dependencies { api 'g:c:1' }\n";
    let inner = "include y\nproject(':a').name = z\n";
    for (settings, root) in [
        (many(60, "x.each {\n", inner), String::new()),
        (
            many(60, "while (x) {\n", "a = b; b = c; c = a + 'x'\n"),
            String::new(),
        ),
        (format!("{twice}f0('a')\nf0(y)\n"), String::new()),
        (opens, String::new()),
        (
            String::new(),
            format!("subprojects {{ {returns} {dep} }}\n"),
        ),
        (
            String::new(),
            format!(
                "subprojects {{ {} }}\n",
                many(60, "if (name != 'x') { if (path == ':y') return\n", dep)
            ),
        ),
    ] {
        let settings = format!("include 'a', 'b'\n{settings}");
        let files = [
            ("settings.gradle", settings.as_str()),
            ("build.gradle", root.as_str()),
            ("a/build.gradle", ""),
            ("b/build.gradle", ""),
        ];
        let modules = super::run(&files).modules.len();
        assert_eq!(modules, 3, "{}", &settings[..60.min(settings.len())]);
    }
}

/// A child that is not known is not the root project, and a script plugin that
/// changes projects can be used by any settings.
#[test]
fn what_is_not_known_of_one_project_leaves_the_others() {
    let of = |settings: &str, more: &[(&str, &str)]| {
        let root = "if (name == 'r') { dependencies { api 'g:c:1' } }\nproject(':b') { dependencies { api 'g:c:1' } }\n";
        let mut files = vec![
            ("settings.gradle", settings),
            ("build.gradle", root),
            ("a/build.gradle", ""),
            ("b/build.gradle", ""),
        ];
        files.extend_from_slice(more);
        rows_of_c(&files)
    };
    let known = ["b/build.gradle", "build.gradle"];
    let base = "rootProject.name = 'r'\ninclude 'a', 'b'\n";
    assert_eq!(of(base, &[]), known);
    let one = format!("{base}rootProject.children.find {{ it.name =~ 'a' }}.name = 'z'\n");
    let rows = of(&one, &[]);
    assert!(rows.contains(&"build.gradle".to_string()), "{rows:?}");
    assert!(rows.contains(&"b/build.gradle?".to_string()), "{rows:?}");
    // By its name it is known what the plugin does, and by another way not.
    let plugin = "logic/src/main/groovy/x.settings.gradle";
    let moves = "rootProject.children.each { it.name = 'q-' + it.name }\n";
    let rows = of(base, &[(plugin, moves)]);
    assert!(rows.contains(&"b/build.gradle?".to_string()), "{rows:?}");
    assert_eq!(of(base, &[(plugin, "println 'x'\n")]), known);
}

/// What leaves a block from within another one, or from within a loop over the
/// projects, is for no more and no less than what it leaves. By Gradle 7.6,
/// 8.14 and 9.2.
#[test]
fn what_leaves_one_case_says_nothing_of_the_next_one() {
    let dep = |p: &str, a: &str| format!("{p}dependencies {{ implementation 'g:{a}:1.4' }}\n");
    let (own, of_p) = (dep("", "c"), dep("p.", "c"));
    let war = "plugins.hasPlugin('war')";
    let cases = [
        (
            format!(
                "for (p in subprojects) {{ switch (p.name) {{ case 'a': if (p.{war}) {{ continue }}\n break\n default: {of_p} }} }}"
            ),
            "b c-bom",
        ),
        (
            format!(
                "subprojects {{ for (x in [1]) {{ switch (name) {{ case 'a': if ({war}) {{ return }}\n case 'b': {own} }} }} }}"
            ),
            "a? b",
        ),
        (
            format!(
                "subprojects {{ switch (name) {{ case 'a': if ({war}) return\n {own} break\n case 'b': {own} }} }}"
            ),
            "a? b",
        ),
        (
            format!(
                "subprojects {{ switch (name) {{ case 'a': if (name != 'b') {{ if (name.size() == 1) {{ break }}\n {own} }}\n break\n case 'b': {own} }} }}"
            ),
            "a? b",
        ),
        // The projects that come behind the one that ends the loop.
        (
            format!("for (p in subprojects) {{ {of_p} if (p.name == 'b') {{ break }} }}"),
            "a? b? c-bom?",
        ),
        (
            format!(
                "for (p in subprojects) {{ {of_p} for (x in [1]) {{ break }}\n switch (p.name) {{ case 'a': break }}\n [1].each {{ return }} }}"
            ),
            "a b c-bom",
        ),
        (
            format!(
                "def f() {{ for (p in subprojects) {{ {of_p} if (p.name == 'b') {{ return }} }} }}\nf()"
            ),
            "a? b? c-bom?",
        ),
        // The first case that has the name is the one that counts.
        (
            format!(
                "subprojects {{ switch (name) {{ case ['a', 'b']: break\n case 'b': {own} break\n case 'c-bom': {own} }} }}"
            ),
            "c-bom root?",
        ),
        (
            format!(
                "subprojects {{ switch (name) {{ case ~/a.*/: break\n case 'a': {own} break\n case 'b': {own} }} }}"
            ),
            "a? b?",
        ),
    ];
    let cases: Vec<(&str, &str)> = cases
        .iter()
        .map(|(root, want)| (root.as_str(), *want))
        .collect();
    check(false, &cases);
}

/// A path that is included again after a call that is not read is that of a
/// project which is known from there on.
#[test]
fn a_path_that_is_included_again_is_known() {
    let of = |settings: &str| {
        rows_of_c(&[
            ("settings.gradle", settings),
            (
                "build.gradle",
                "configure(subprojects - findProject(':b')) { dependencies { api 'g:c:1' } }\n",
            ),
            (
                "inc.gradle",
                "include 'a', 'b'\nproject(':a').projectDir = file('here/a')\n",
            ),
            ("here/a/build.gradle", ""),
            ("b/build.gradle", ""),
        ])
    };
    let again = "x(settings)\napply from: 'inc.gradle'\n";
    assert_eq!(of(&again.repeat(2)), ["here/a/build.gradle"]);
    let open = ["b/build.gradle?", "here/a/build.gradle?"];
    assert_eq!(of("apply from: 'inc.gradle'\nx(settings)\n"), open);
}
