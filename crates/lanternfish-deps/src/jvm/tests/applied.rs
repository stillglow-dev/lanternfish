//! Scripts that are applied in a block, publications that a module changes, and
//! what the plugins publish by themselves. What is wanted is what Gradle 8.14
//! has of the same build.

use super::blocks::build;
use super::publications::{check, of};

const PUB: &str =
    "apply plugin: 'maven-publish'\npublishing { publications { m(MavenPublication) { X } } }\n";

/// The publications of a build whose scripts can apply `pub.gradle`, `two.gradle`
/// and `b/near.gradle`.
fn applied(kotlin: bool, root: &str, body: &str) -> String {
    let quoted = root.replace("P;", "apply from: \"$rootDir/pub.gradle\"\n");
    let group = match kotlin {
        true => "allprojects { group = \"g\"; version = \"1\" }",
        false => "allprojects { group = 'g'; version = '1' }",
    };
    let mut files = build(kotlin, "", &format!("{group}\n{quoted}"), "");
    let script = PUB.replace('X', body);
    files.push(("pub.gradle".into(), script.clone()));
    files.push((
        "two.gradle".into(),
        "apply from: \"$rootDir/pub.gradle\"\n".into(),
    ));
    let each = "subprojects { apply from: \"$rootDir/pub.gradle\" }\n";
    files.push(("each.gradle".into(), each.into()));
    files.push(("b/near.gradle".into(), script));
    of(&files)
}

/// A script that is applied inside a block is one for the projects of that.
#[test]
fn a_script_applied_in_a_block_is_for_its_projects() {
    let mut wrong = Vec::new();
    for (root, want) in [
        ("P;", ".=g:r"),
        ("subprojects { P; }", "a/c=g:c a=g:a b=g:b"),
        ("allprojects { P; }", ".=g:r a/c=g:c a=g:a b=g:b"),
        ("project(':a') { P; }", "a=g:a"),
        ("project(':a').apply from: \"$rootDir/pub.gradle\"", "a=g:a"),
        ("project(':a') { subprojects { P; } }", "a/c=g:c"),
        (
            "configure([project(':a'), project(':b')]) { P; }",
            "a=g:a b=g:b",
        ),
        (
            "configure(subprojects.findAll { it.name != 'a' }) { P; }",
            "a/c=g:c b=g:b",
        ),
        ("subprojects { if (name != 'a') { P; } }", "a/c=g:c b=g:b"),
        ("subprojects { if (name == 'a') P; }", "a=g:a"),
        ("subprojects { if (x) { P; } }", "a/c=g:c? a=g:a? b=g:b?"),
        (
            "subprojects { apply plugin: 'maven-publish'\n pluginManager.withPlugin('maven-publish') { P; } }",
            "a/c=g:c a=g:a b=g:b",
        ),
        (
            "subprojects { pluginManager.withPlugin('java') { P; } }",
            "",
        ),
        // Up to Gradle 8 it is applied to the root project.
        (
            "subprojects { apply plugin: 'maven-publish'\n plugins.withId('maven-publish') { P; } }",
            "a/c=g:c? a=g:a? b=g:b? ~g:r",
        ),
        ("subprojects { plugins.withId('java') { P; } }", "~g:r"),
        (
            "subprojects { afterEvaluate { P; } }",
            "a/c=g:c? a=g:a? b=g:b? ~g:r",
        ),
        (
            "subprojects { afterEvaluate { project.P; } }",
            "a/c=g:c a=g:a b=g:b",
        ),
        ("project(':a').afterEvaluate { P; }", ".=g:r"),
        // One that applies the other, in a block and as a block.
        (
            "subprojects { apply from: \"$rootDir/two.gradle\" }",
            "a/c=g:c a=g:a b=g:b",
        ),
        ("apply from: 'each.gradle'", "a/c=g:c a=g:a b=g:b"),
        (
            "project(':a') { apply from: \"$rootDir/each.gradle\" }",
            "a/c=g:c",
        ),
        // For projects that a filter which is not read may leave out.
        (
            "configure(subprojects.findAll { it.name != 'a' && q }) { P; }",
            "a/c=g:c? b=g:b?",
        ),
        // For projects that are not known.
        ("configure(q) { P; }", "a/c=g:c? a=g:a? b=g:b? ~g:r"),
        // By a path from the folder of the project.
        ("project(':b') { apply from: 'near.gradle' }", "b=g:b"),
        // In the block of a task: nothing says that it runs.
        (
            "subprojects { tasks.register('t') { P; } }",
            "a/c=g:c? a=g:a? b=g:b?",
        ),
    ] {
        let found = applied(false, root, "");
        if found != want {
            wrong.push(format!("{root}: {found}, not {want}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // Its names are those of the project that it is run for.
    assert_eq!(
        applied(
            false,
            "subprojects { P; }",
            "artifactId = \"x-${project.name}\""
        ),
        "a/c=g:x-c a=g:x-a b=g:x-b"
    );
    for (root, want) in [
        (
            "subprojects { apply(from = \"$rootDir/pub.gradle\") }",
            "a/c=g:c a=g:a b=g:b",
        ),
        (
            "project(\":a\") { apply(from = \"$rootDir/pub.gradle\") }",
            "a=g:a",
        ),
        (
            "subprojects { apply { from(\"$rootDir/pub.gradle\") } }",
            "a/c=g:c a=g:a b=g:b",
        ),
        (
            "subprojects { if (name == \"a\") apply(from = \"$rootDir/pub.gradle\") }",
            "a=g:a",
        ),
    ] {
        assert_eq!(applied(true, root, ""), want, "{root}");
    }
}

/// A project without a script has it from the module of the root.
#[test]
fn an_applied_script_publishes_a_project_without_a_script() {
    let root = "allprojects { group = 'g'; version = '1' }\nproject(':d') { apply from: \"$rootDir/pub.gradle\" }";
    let mut files = build(false, "include 'd'", root, "");
    files.push(("pub.gradle".into(), PUB.replace('X', "artifactId = 'x'")));
    assert_eq!(of(&files), ".=g:x");
}

/// What a script declares before the one that it applies comes first.
#[test]
fn an_applied_script_runs_at_its_place() {
    let change = "publishing { publications { m { artifactId = 'x' } } }";
    let of = |a: &str| {
        let mut files = build(false, "", "allprojects { group = 'g'; version = '1' }", a);
        files.push(("pub.gradle".into(), PUB.replace('X', "artifactId = 'p'")));
        files.push(("a/over.gradle".into(), change.into()));
        of(&files)
    };
    let from = "apply from: \"$rootDir/pub.gradle\"";
    assert_eq!(of(from), "a=g:p");
    assert_eq!(of(&format!("{from}\n{change}")), "a=g:x");
    assert_eq!(of(&format!("{from}\napply from: 'over.gradle'")), "a=g:x");
    let before = "apply plugin: 'maven-publish'\npublishing { publications { n(MavenPublication) { artifactId = 'n' } } }";
    assert_eq!(of(&format!("{before}\n{from}")), "a=g:n a=g:p");
    let twice = "publishing { publications { m(MavenPublication) { artifactId = 'x' } } }";
    let own = format!("apply plugin: 'maven-publish'\n{twice}\n{from}");
    assert_eq!(of(&own), "a=g:p");
}

/// What the module itself says of a publication that a block for all makes wins,
/// also when a condition of that is not read.
#[test]
fn what_a_module_says_of_a_shared_publication_wins() {
    let root = |body: &str| {
        format!(
            "subprojects {{ M;if (x) {{ publishing {{ publications {{ m(MavenPublication) {{ {body} }} }} }} }} }}"
        )
    };
    let a = |body: &str| {
        format!("publishing {{ publications {{ m(MavenPublication) {{ {body} }} }} }}")
    };
    let (none, all) = (
        root(""),
        root("artifactId = \"x-${project.name}\"\n groupId = 'h'"),
    );
    let rest = "a/c=g:c? b=g:b?";
    check(&[
        (
            &none,
            &a("artifactId = 'own-a'"),
            &format!("{} a=g:own-a b=g:b?", "a/c=g:c?"),
        ),
        (&none, &a("groupId = 'k'"), "a/c=g:c? a=k:a b=g:b?"),
        (&none, &a("version = '3'"), "a/c=g:c? a=g:a@3 b=g:b?"),
        (&none, &a(""), "a/c=g:c? a=g:a b=g:b?"),
        (
            &all,
            &a("artifactId = 'own-a'\n groupId = 'k'\n version = '3'"),
            "a/c=h:x-c? a=k:own-a@3 b=h:x-b?",
        ),
        // Only its group: the name is one of two.
        (
            &all,
            &a("groupId = 'k'"),
            "a/c=h:x-c? a=k:x-a b=h:x-b? ~k:*",
        ),
        // The same group again, and said for certain now.
        (
            &all,
            &a("groupId = 'h'\n artifactId = 'y'"),
            "a/c=h:x-c? a=h:y b=h:x-b?",
        ),
        // Another one with the name of one that is certain.
        (
            "",
            "M;publishing { publications { m(MavenPublication) } }\nif (x) { publishing { publications { n(MavenPublication) } } }",
            "a=g:a",
        ),
        // By its name alone, which says that it is there.
        (
            &all,
            "publishing { publications { m { artifactId = 'own-a' } } }",
            "a/c=h:x-c? a=h:own-a b=h:x-b?",
        ),
        (
            &all,
            "publishing.publications.named('m') { it.artifactId = 'own-a' }",
            "a/c=h:x-c? a=h:own-a b=h:x-b?",
        ),
        // A block that need not run changes nothing for certain.
        (
            &none,
            &format!("if (y) {{ {} }}", a("artifactId = 'own-a'")),
            &format!("{rest} ~g:*").replace(" b", " a=g:own-a? b"),
        ),
        // What waits for the end of the project comes last.
        (
            "subprojects { M;afterEvaluate { publishing { publications { m(MavenPublication) { artifactId = 'z' } } } } }",
            &a("artifactId = 'own-a'"),
            "a/c=g:z a=g:z b=g:z",
        ),
    ]);
    // One that both branches make, with a group in one of them.
    let one = |body: &str| {
        format!("publishing {{ publications {{ m(MavenPublication) {{ {body} }} }} }}")
    };
    let either = format!(
        "subprojects {{ M;if (x) {{ {} }} else {{ {} }} }}",
        one("groupId = 'h'"),
        one("")
    );
    check(&[
        (
            &either,
            &a("groupId = 'h'"),
            "a/c=h:c? a=h:a b=h:b? ~*:b ~*:c",
        ),
        (
            &either,
            &a("groupId = 'k'"),
            "a/c=h:c? a=k:a b=h:b? ~*:b ~*:c",
        ),
    ]);
    let kotlin = |a: &str| {
        let plugin = "apply(plugin = \"maven-publish\")";
        let shared = "configure<PublishingExtension> { publications { create<MavenPublication>(\"m\") { groupId = \"h\" } } }";
        let root = format!(
            "allprojects {{ group = \"g\"; version = \"1\" }}\nsubprojects {{ {plugin}\n if (x) {{ {shared} }} }}"
        );
        of(&build(true, "", &root, a))
    };
    for (own, want) in [
        (
            "named<MavenPublication>(\"m\") { artifactId = \"own-a\" }",
            "a=h:own-a",
        ),
        (
            "getByName<MavenPublication>(\"m\") { groupId = \"k\" }",
            "a=k:a",
        ),
        (
            "val m by getting(MavenPublication::class) { artifactId = \"own-a\" }",
            "a=h:own-a",
        ),
        // One that it makes itself: whether it has the group of the other is open.
        (
            "maybeCreate<MavenPublication>(\"m\").apply { groupId = \"k\" }",
            "a=k:a",
        ),
    ] {
        let a = format!("configure<PublishingExtension> {{ publications {{ {own} }} }}");
        let found = kotlin(&a);
        let found = found.split(' ').find(|p| p.starts_with("a="));
        assert_eq!(found, Some(want), "{own}");
    }
}

/// A block for all publications that are there gives each what it says.
#[test]
fn a_block_for_all_publications_says_what_it_changes() {
    let of_a = |body: &str| format!("M;publishing {{ publications {{ {body} }} }}");
    let all = [
        (
            "m(MavenPublication)\n withType(MavenPublication) { groupId = 'h' }",
            "a=h:a",
        ),
        (
            "withType(MavenPublication) { groupId = 'h' }\n m(MavenPublication)",
            "a=h:a",
        ),
        (
            "m(MavenPublication)\n withType(MavenPublication).configureEach { groupId = 'h' }",
            "a=h:a",
        ),
        ("m(MavenPublication)\n all { groupId = 'h' }", "a=h:a"),
        (
            "m(MavenPublication)\n each { p -> p.groupId = 'h' }",
            "a=h:a",
        ),
        // A block of its own runs after one that was there before it.
        (
            "withType(MavenPublication) { artifactId = 'x' }\n m(MavenPublication) { artifactId = 'y' }",
            "a=g:y",
        ),
        (
            "m(MavenPublication) { artifactId = 'y' }\n withType(MavenPublication) { artifactId = 'x' }",
            "a=g:x",
        ),
        // For some of them, or behind a condition: open.
        (
            "m(MavenPublication)\n withType(MavenPublication).matching { it.name == 'n' }.all { groupId = 'h' }",
            "~*:*",
        ),
        (
            "m(MavenPublication)\n if (x) { withType(MavenPublication) { artifactId = 'x' } }",
            "a=g:x ~g:*",
        ),
        (
            "m(MavenPublication)\n withType(MavenPublication) { artifactId = q }",
            "a=g:a ~g:*",
        ),
        (
            "m(MavenPublication)\n withType(MavenPublication) { if (x) artifactId = 'x' else artifactId = 'z' }",
            "a=g:a ~g:*",
        ),
    ];
    let cases: Vec<(String, &str)> = all.map(|(body, want)| (of_a(body), want)).into();
    let cases: Vec<(&str, &str, &str)> =
        cases.iter().map(|(a, want)| ("", &a[..], *want)).collect();
    check(&cases);
}

/// Of a publication that each branch makes it is not known what it says.
#[test]
fn a_publication_that_two_branches_make_is_one_of_two() {
    let one = |body: &str| {
        format!("publishing {{ publications {{ m(MavenPublication) {{ {body} }} }} }}")
    };
    let two = |a: &str, b: &str| format!("M;if (x) {{ {} }} else {{ {} }}", one(a), one(b));
    check(&[
        ("", &two("groupId = 'h'", ""), "a=h:a? ~*:a"),
        ("", &two("", "groupId = 'h'"), "a=h:a? ~*:a"),
        ("", &two("artifactId = 'y'", ""), "a=g:y? ~g:*"),
        ("", &two("artifactId = 'y'", "artifactId = 'y'"), "a=g:y?"),
    ]);
}

/// A publication that is made in a loop or a call is found, and one that a script
/// names and nothing that is read makes is there beside others.
#[test]
fn a_publication_that_only_a_name_tells_of_is_there() {
    check(&[
        (
            "",
            "M;publishing { publications { q?.let { m(MavenPublication) { artifactId = 'x' } } } }",
            "a=g:x?",
        ),
        (
            "",
            "M;publishing { publications { if (q) { m(MavenPublication) }\n named('m') { pom { } } } }",
            "a=g:a",
        ),
        (
            "",
            "M;publishing { publications { named('n') { artifactId = 'x' } } }",
            "a=g:a a=g:x ~g:*",
        ),
        (
            "",
            "M;publishing { publications { named('n') { pom { } } } }",
            "a=g:a?",
        ),
        (
            "",
            "M;publishing { publications { m(MavenPublication) { artifactId = 'x' } } }\nmake(publishing) { create('n', MavenPublication) }",
            "a=g:a a=g:x ~g:*",
        ),
    ]);
}

/// A dependency on a project with several publications is one on the one with its
/// name.
#[test]
fn a_project_is_named_by_the_publication_with_its_name() {
    let two = "publishing { publications { n(MavenPublication) { artifactId = 'a-all' }\n m(MavenPublication) } }";
    let root = "allprojects { group = 'g'; version = '1' }\nproject(':b') { dependencies { implementation project(':a') } }";
    let files = build(
        false,
        "",
        root,
        &format!("apply plugin: 'maven-publish'\n{two}"),
    );
    assert_eq!(of(&files), "a=g:a a=g:a-all");
    let out = super::blocks::read(&files);
    let names = out.dependencies.iter().map(|d| d.coordinate.name.as_str());
    assert_eq!(names.collect::<Vec<_>>(), ["g:a"]);
}

/// A plugin that only makes it possible to publish does not publish: without a
/// publication the name is none that is certain.
#[test]
fn a_plugin_without_a_publication_is_no_certain_name() {
    check(&[
        ("", "M;", "a=g:a?"),
        ("", "apply plugin: 'java-platform'\nM;", "a=g:a?"),
        ("subprojects { M; }", "", "a/c=g:c? a=g:a? b=g:b?"),
        // These publish by themselves.
        ("", "apply plugin: 'com.vanniktech.maven.publish'", "a=g:a"),
        // Another one here says what it publishes, and all is read.
        (
            "",
            "M;publishing { publications { m(MavenPublication) } }\nproject(':b') { M; }",
            "a=g:a",
        ),
    ]);
    // Code of the build that makes one.
    let mut files = build(
        false,
        "",
        "allprojects { group = 'g' }",
        "apply plugin: 'c'\napply plugin: 'maven-publish'",
    );
    assert_eq!(of(&files), "a=g:a?");
    let code =
        "class C { void apply(p) { p.publishing.publications.create('m', MavenPublication) } }";
    files.push(("buildSrc/src/main/groovy/C.groovy".into(), code.into()));
    assert_eq!(of(&files), "a=g:a");
}

/// The plugin for plugins makes a publication of the project, and one for each
/// plugin by its id.
#[test]
fn the_plugin_for_plugins_publishes_by_itself() {
    let ids = "gradlePlugin { plugins { x { id = 'my.x'; implementationClass = 'X' } } }";
    let plugin = format!("apply plugin: 'java-gradle-plugin'\n{ids}");
    let with = |more: &str| format!("{plugin}\n{more}");
    let marker = "my.x:my.x.gradle.plugin";
    check(&[
        ("", &with("M;"), &format!("a=g:a a={marker}")),
        ("", &with(""), "a/c=g:c a=g:a b=g:b"),
        (
            "",
            &with("M;publishing { publications { m(MavenPublication) { artifactId = 'y' } } }"),
            &format!("a=g:a a=g:y a={marker}"),
        ),
        (
            "",
            &with(
                "M;publishing { publications { pluginMaven(MavenPublication) { artifactId = 'y' } } }",
            ),
            &format!("a=g:y a={marker}"),
        ),
        (
            "",
            &with("M;publishing.publications.named('pluginMaven') { artifactId = 'y' }"),
            &format!("a=g:y a={marker}"),
        ),
        (
            "",
            &with("M;publishing { publications { withType(MavenPublication) { groupId = 'h' } } }"),
            &format!("a=h:a a={marker}"),
        ),
        // One whose condition does not hold for it, which is not all.
        (
            "subprojects { M;if (name != 'a') { publishing { publications { m(MavenPublication) } } } }",
            &with(""),
            &format!("a/c=g:c a=g:a a={marker} b=g:b"),
        ),
        (
            "",
            &with("M;gradlePlugin.automatedPublishing = false"),
            "a=g:a?",
        ),
        ("", &with("M;").replace("'my.x'", "q"), "a=g:a ~*:*"),
        // Whether they are published by themselves can be open.
        (
            "",
            &with("M;if (q) { gradlePlugin.automatedPublishing = false }"),
            &format!("a=g:a? a={marker}?"),
        ),
        (
            "",
            &with("M;gradlePlugin.automatedPublishing = q"),
            &format!("a=g:a? a={marker}?"),
        ),
        (
            "",
            &with("M;gradlePlugin.automatedPublishing = true"),
            &format!("a=g:a a={marker}"),
        ),
    ]);
}

/// Gradle does not hand the group of the root project on.
#[test]
fn a_group_of_the_root_is_not_that_of_the_others() {
    const DECLARED: &str =
        "apply plugin: 'maven-publish'\npublishing { publications { m(MavenPublication) } }";
    let of = |root: &str, more: &[(&str, &str)]| {
        let mut files = build(false, "", root, DECLARED);
        files[3].1 = DECLARED.into();
        files.extend(more.iter().map(|(p, t)| (p.to_string(), t.to_string())));
        of(&files)
    };
    let (own, version) = ("group = 'g'", "\nallprojects { version = '1' }");
    // That of a project is made of the names above it.
    assert_eq!(of(&format!("{own}{version}"), &[]), "a/c=r.a:c a=r:a");
    assert_eq!(
        of(
            &format!("all{own}").replace(
                "group = 'g'",
                "projects { group = 'g' }\nallprojects { version = '1' }"
            ),
            &[]
        ),
        "a/c=g:c a=g:a"
    );
    // Something that is not read can give it one.
    let unread = format!("{own}{version}\napply plugin: 'y.z'");
    assert_eq!(of(&unread, &[]), "a/c=g:c a=g:a ~*:a ~*:c");
    let away = format!("{own}{version}\nproject(':a').group = q");
    // That of the other one is known.
    assert_eq!(of(&away, &[]), "a/c=r.a:c a=g:a ~*:a");
    // Code of the build that hands it on, to the projects that use some.
    for code in [
        "class C { void apply(Project p) { p.setProperty(\"group\", p.getRootProject().findProperty(\"group\")) } }",
        "class C { void apply(Project p) { p.group = p.rootProject.group } }",
        "class C { void apply(Project p) { p.setGroup(p.getRootProject().getGroup()); } }",
    ] {
        let mut files = build(
            false,
            "",
            &unread,
            &format!("{DECLARED}\napply plugin: 'c'"),
        );
        files.push(("buildSrc/src/main/groovy/C.groovy".into(), code.into()));
        assert_eq!(super::publications::of(&files), "a=g:a", "{code}");
    }
}

/// That a script is not applied to one project says nothing of the others.
#[test]
fn a_script_that_is_not_applied_says_nothing_of_others() {
    let root = "allprojects { group = 'g'; version = '1' }\nproject(':b') { if (name == 'q') { apply from: rootProject.file('each.gradle') } }";
    let own = "apply plugin: 'maven-publish'\napply plugin: 'y.z'";
    let mut files = build(false, "", root, own);
    let each = format!("subprojects {{ {} }}\n", PUB.replace('X', ""));
    files.push(("each.gradle".into(), each));
    assert_eq!(of(&files), "a=g:a?");
}

/// What stands in the closure of `afterEvaluate` in a block for others: a bare `apply`
/// is for the root project up to Gradle 8, and so is then what needs its plugin.
#[test]
fn a_late_plugin_can_be_one_of_the_root_project() {
    let with = |body: &str| {
        let root = format!("allprojects {{ group = 'g' }}\nsubprojects {{ {body} }}");
        of(&build(false, "", &root, ""))
    };
    let p = "publishing { publications { m(MavenPublication) { } } }";
    let plugin = "apply plugin: 'maven-publish'";
    let every = "a/c=g:c a=g:a b=g:b";
    assert_eq!(
        with(&format!("afterEvaluate {{ {plugin}\n {p} }}")),
        "a/c=g:c? a=g:a? b=g:b? ~g:r"
    );
    let own = format!("afterEvaluate {{ project.{plugin}\n {p} }}");
    assert_eq!(with(&own), every);
    assert_eq!(with(&format!("{plugin}\n afterEvaluate {{ {p} }}")), every);
    // Another plugin does not matter to it, and neither does one that is there.
    let java = format!("{plugin}\n afterEvaluate {{ apply plugin: 'java'\n {p} }}");
    assert_eq!(with(&java), every);
    let twice = format!("{plugin}\n afterEvaluate {{ {plugin}\n {p} }}");
    assert_eq!(with(&twice), "a/c=g:c a=g:a b=g:b ~g:r");
    // Kotlin has no such method.
    let kotlin = "subprojects { afterEvaluate { P; } }";
    let kotlin = applied(
        true,
        &kotlin.replace("P;", "apply(from = \"$rootDir/pub.gradle\")\n"),
        "",
    );
    assert_eq!(kotlin, every);
}
