//! When the scripts of a build run: what a block runs later, a script that such a block
//! applies, a convention script, a function, and the order of the projects. A value that
//! is read holds for its place. What is wanted is what Gradle 7.6, 8.14 and 9.2 have of
//! the same build; `~` and `!` are for what is not known.

use super::blocks::{read, rows};
use super::coords::{files, of};

/// The group `org.late` and the version 9, by a script of the root folder.
const X: &str = "apply from: rootProject.file('late.gradle')";
const LATE: &str = "group = 'org.late'\nversion = '9'\n";

/// Every project below the root has the group `g` and the version 1.
const ROOT: &str = "subprojects { group = 'g'\n version = '1' }";

/// What `:a` reads of itself.
const READ: &str = "dependencies { implementation \"g:v:${project.version}\" }";

/// The name of `:a` with its version, and the version that `g:v` has there.
fn a_of(files: &[(String, String)]) -> String {
    let own = of(files);
    let own = own.split(' ').find(|n| n.starts_with("a="));
    let read = rows(&read(files));
    let read = read
        .split(' ')
        .find(|n| n.starts_with('a') && !n.starts_with("a/"));
    format!("{} {}", own.unwrap_or("-"), read.unwrap_or("-"))
}

fn with(root: &str, own: &str, more: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut all = files(root, own);
    all.push(("late.gradle".into(), LATE.into()));
    for (path, text) in more {
        all.retain(|(p, _)| p != path);
        all.push((path.to_string(), text.to_string()));
    }
    all
}

type Case<'c> = (&'c str, &'c str, &'c [(&'c str, &'c str)], &'c str);

fn check(cases: &[Case<'_>]) {
    let mut wrong = Vec::new();
    for (root, own, more, want) in cases {
        let text = |s: &str| s.replace("X;", X).replace("READ;", READ);
        let more: Vec<(&str, String)> = more.iter().map(|(p, t)| (*p, text(t))).collect();
        let more: Vec<(&str, &str)> = more.iter().map(|(p, t)| (*p, t.as_str())).collect();
        let root = format!("{ROOT}\n{}", text(root));
        let got = a_of(&with(&root, &text(own), &more));
        if got != *want {
            wrong.push(format!("{root} / {own} {more:?}:\n  {got}\n  not {want}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

const CONV: &str = "buildSrc/src/main/groovy/conv.gradle";

/// A script that a block applies which runs later has nothing for what comes before.
#[test]
fn a_script_applied_later_holds_for_what_comes_after_it() {
    check(&[
        ("", "X;\nREAD;", &[], "a=org.late:a@9 a=9"),
        ("", "READ;\nX;", &[], "a=org.late:a@9 a"),
        ("", "afterEvaluate { X; }\nREAD;", &[], "a=org.late:a@9 a"),
        (
            "",
            "afterEvaluate { X; }\nREAD;\nversion = '3'",
            &[],
            "a=org.late:a@9 a",
        ),
        ("", "afterEvaluate { X;\nREAD; }", &[], "a=org.late:a@9 a=9"),
        (
            "subprojects { afterEvaluate { project.X; } }",
            "READ;\nversion = '3'",
            &[],
            "a=org.late:a@9 a",
        ),
        (
            "gradle.projectsEvaluated { project(':a') { X; } }",
            "READ;",
            &[],
            "a=org.late:a@9 a",
        ),
        // Those of a build are loaded when its scripts run, and no task runs by then.
        (
            "gradle.projectsLoaded { subprojects { X; } }",
            "READ;",
            &[],
            "a=g:a@1 a",
        ),
        (
            "",
            "tasks.register('t') { doLast { X; } }\nREAD;",
            &[],
            "a=g:a@1 a",
        ),
        (
            "",
            "tasks.create('t') { doFirst { X; } }\nREAD;",
            &[],
            "a=g:a@1 a",
        ),
        // Before the script of the project, when that has not begun.
        (
            "subprojects { beforeEvaluate { project.X; } }",
            "READ;",
            &[],
            "a=org.late:a@9 a=9",
        ),
        (
            "subprojects { beforeEvaluate { project.X; } }",
            "version = '3'\nREAD;",
            &[],
            "a=org.late:a@3 a=3",
        ),
        ("", "beforeEvaluate { X; }\nREAD;", &[], "a=g:a@1 a"),
    ]);
}

/// The same through another script, a convention script or a function, and in turn.
#[test]
fn what_a_later_block_reaches_runs_later_too() {
    check(&[
        (
            "",
            "afterEvaluate { X; }\nREAD;",
            &[
                (
                    "late.gradle",
                    "apply from: rootProject.file('more.gradle')\n",
                ),
                ("more.gradle", LATE),
            ],
            "a=org.late:a@9 a",
        ),
        (
            "",
            "X;\nREAD;",
            &[(
                "late.gradle",
                "afterEvaluate { version = '9' }\nversion = '5'\n",
            )],
            "a=g:a@9 a=5",
        ),
        (
            "",
            "afterEvaluate { project.apply plugin: 'conv' }\nREAD;",
            &[(CONV, LATE)],
            "a=org.late:a@9 a",
        ),
        (
            "",
            "X;\nREAD;",
            &[
                (
                    "late.gradle",
                    "afterEvaluate { project.apply plugin: 'conv' }\n",
                ),
                (CONV, LATE),
            ],
            "a=org.late:a@9 a",
        ),
        // A convention script of a script that is applied by its path.
        (
            "",
            "X;\nREAD;",
            &[("late.gradle", "apply plugin: 'conv'\n"), (CONV, LATE)],
            "a=org.late:a@9 a=9",
        ),
        // A function runs where it is called.
        (
            "",
            "def f() { version = '9' }\nversion = '3'\nREAD;\nf()",
            &[],
            "a=g:a@9 a=3",
        ),
        (
            "",
            "def f() { version = '9' }\nf()\nREAD;\nversion = '3'",
            &[],
            "a=g:a@3 a=9",
        ),
        (
            "",
            "def f() { version = '9' }\nafterEvaluate { f() }\nREAD;\nversion = '3'",
            &[],
            "a=g:a@! a",
        ),
        (
            "",
            "def f = { version = '9' }\nversion = '3'\nREAD;\nf()",
            &[],
            "a=g:a@9 a=3",
        ),
        // Twice, or by a name that is handed on: at any time.
        (
            "",
            "def f() { version = '9' }\nf()\nversion = '3'\nREAD;\nf()",
            &[],
            "a=g:a@! a~",
        ),
        (
            "",
            "def f = { version = '9' }\nafterEvaluate(f)\nREAD;\nversion = '3'",
            &[],
            "a=g:a@! a~",
        ),
    ]);
}

/// What runs when something asks for it, and not in its place, leaves the value open.
#[test]
fn a_block_that_runs_at_some_time_leaves_the_version_open() {
    check(&[
        (
            "",
            "configurations.configureEach { project.version = '9' }\nREAD;",
            &[],
            "a=g:a@! a~",
        ),
        ("", "configurations.all { X; }\nREAD;", &[], "a=~g:a@! a~"),
        (
            "",
            "tasks.register('t') { project.version = '9' }\nversion = '3'\nREAD;",
            &[],
            "a=g:a@! a~",
        ),
        (
            "",
            "tasks.register('t') { version = '9' }\nREAD;",
            &[],
            "a=g:a@! a~",
        ),
        // A lazy value only reads.
        (
            "",
            "def v = provider { project.version }\nREAD;\nversion = '3'",
            &[],
            "a=g:a@3 a",
        ),
        // One that waits for a plugin runs at once when that is there.
        (
            "",
            "plugins.withId('maven-publish') { version = '9' }\nversion = '3'\nREAD;",
            &[],
            "a=g:a@3 a=3",
        ),
        (
            "",
            "version = '3'\npluginManager.withPlugin('maven-publish') { version = '9' }\nREAD;",
            &[],
            "a=g:a@9 a=9",
        ),
        (
            "",
            "plugins.withId('base') { version = '9' }\nversion = '3'\nREAD;\napply plugin: 'base'",
            &[],
            "a=g:a@! a~",
        ),
    ]);
}

/// A name or a version is also given in these ways.
#[test]
fn a_version_is_given_in_many_ways() {
    check(&[
        ("", "version('3')\nREAD;", &[], "a=g:a@3 a=3"),
        ("", "group('h')\nREAD;", &[], "a=h:a@1 a"),
        ("", "project['version'] = '3'\nREAD;", &[], "a=g:a@3 a=3"),
        ("", "project.\"version\" = '3'\nREAD;", &[], "a=g:a@3 a=3"),
        ("", "setProperty('version', '3')\nREAD;", &[], "a=g:a@3 a~"),
        (
            "",
            "setProperty('ver' + 'sion', '3')\nREAD;",
            &[],
            "a=~g:a@! a~",
        ),
        ("", "getProject().version = '3'\nREAD;", &[], "a=g:a@! a~"),
        // Nothing of the block has a version, so it is that of the project.
        (
            "",
            "repositories { version = '3' }\nREAD;",
            &[],
            "a=g:a@! a~",
        ),
        // More is added to what is there.
        ("", "version += '-x'\nREAD;", &[], "a=g:a@! a~"),
        ("", "group += '.x'\nREAD;", &[], "a=~g:a@1 a"),
        (
            "project(':a') { version += '-x' }",
            "READ;",
            &[],
            "a=g:a@! a~",
        ),
        // A variable of the script hides the name in its block, and nowhere else.
        (
            "",
            "if (true) { def version = '7'\n version = '8' }\nREAD;",
            &[],
            "a=g:a@1 a",
        ),
        (
            "",
            "if (true) { def version = '7' }\nversion = '8'\nREAD;",
            &[],
            "a=g:a@8 a=8",
        ),
        (
            "",
            "def version = '7'\nversion = '8'\nREAD;",
            &[],
            "a=g:a@1 a",
        ),
        (
            "",
            "def f(version) { version = '8' }\nf('2')\nREAD;",
            &[],
            "a=g:a@1 a",
        ),
    ]);
}

/// A block that runs once for each project, around one for others, has the last word at
/// a place that is not that of the text.
#[test]
fn a_block_over_projects_in_another_one_has_no_place() {
    check(&[
        (
            "allprojects.each { p -> p.allprojects { version = '2' }\n p.subprojects.each { it.version = '3' } }",
            "READ;",
            &[],
            "a=g:a@! a~",
        ),
        (
            "subprojects { p -> project(':a').version = '2'\n p.version = '3' }",
            "READ;",
            &[],
            "a=g:a@! a~",
        ),
        // Nothing runs it when there is no project around it.
        (
            "project(':b').subprojects { project(':a').version = '2' }",
            "READ;",
            &[],
            "a=g:a@1 a",
        ),
        (
            "project(':a').subprojects { project(':a').version = '2' }",
            "READ;",
            &[],
            "a=g:a@2 a=2",
        ),
        // What a loop gives comes back to what stands before it.
        (
            "",
            "[1, 2].each { READ;\n version = '3' }",
            &[],
            "a=g:a@3 a~",
        ),
        ("", "[1].each { READ;\n version = '3' }", &[], "a=g:a@3 a"),
        // Each project of a list, and one alone.
        (
            "subprojects.findAll { it.name == 'a' }.each { p -> p.version = '3' }",
            "READ;",
            &[],
            "a=g:a@3 a=3",
        ),
        (
            "subprojects.findAll { it.name == 'b' }.each { p -> p.version = '3' }",
            "READ;",
            &[],
            "a=g:a@1 a",
        ),
        (
            "project(':a') { [project].each { p -> p.version = '3' } }",
            "READ;",
            &[],
            "a=g:a@3 a=3",
        ),
    ]);
}

/// Of the projects that are as deep as each other, the one that comes first runs first:
/// without a look at small and capital letters, and by each part of the path.
#[test]
fn projects_run_in_the_order_of_their_paths() {
    let order = |a: &str, b: &str| {
        // The first one gives both a version, and so does the second one.
        let dir = |p: &str| format!("{}/build.gradle", p[1..].replace(':', "/"));
        let gives =
            |v: &str| format!("project('{a}').version = '{v}'\nproject('{b}').version = '{v}'\n");
        let publish = "apply plugin: 'maven-publish'\npublishing { publications { m(MavenPublication) { } } }\n";
        let files = [
            (
                "settings.gradle".to_string(),
                format!("rootProject.name = 'r'\ninclude '{a}', '{b}'\n"),
            ),
            (
                "build.gradle".to_string(),
                "allprojects { group = 'g' }\n".to_string(),
            ),
            (dir(a), format!("{publish}{}", gives("1"))),
            (dir(b), format!("{publish}{}", gives("2"))),
        ];
        let all = of(&files);
        match (all.contains("@2"), all.contains("@1"), all.contains('!')) {
            (true, false, false) => '<',
            (false, true, false) => '>',
            _ => '?',
        }
    };
    for (first, then) in [
        (":a", ":B"),
        (":B", ":Z"),
        (":A", ":a"),
        (":B", ":b"),
        (":a10", ":a2"),
        (":1x", ":a"),
        (":a", ":a-b"),
        (":a-b", ":a.b"),
        (":a.b", ":a1"),
        (":a1", ":a_b"),
        (":a_b", ":ab"),
        (":_x", ":a"),
        (":x", ":X-core"),
        (":x_core", ":xCore"),
        // The less deep one, whatever it is called.
        (":z", ":a:b"),
        (":a:z", ":a-b:c"),
        (":E:h", ":e:a"),
        (":z:a", ":z:B"),
    ] {
        assert_eq!(order(first, then), '<', "{first} {then}");
        assert_eq!(order(then, first), '>', "{then} {first}");
    }
}

/// The settings can give a project another name, and then it runs by that.
#[test]
fn a_project_with_another_name_runs_by_that() {
    let with = |more: &str| {
        let mut all = files("", "project(':b').version = '2'\nversion = '2'\n");
        all.retain(|(p, _)| p != "a/c/build.gradle");
        all[0].1 = format!("rootProject.name = 'r'\ninclude 'a', 'b'\n{more}\n");
        let b = all.iter_mut().find(|(p, _)| p == "b/build.gradle");
        b.expect("a script").1 +=
            "version = '3'\nrootProject.childProjects.values().each { it.version = '3' }\n";
        of(&all)
    };
    // `:a`, and then `:b`.
    assert_eq!(with(""), "a=r:a@! b=r:b@3");
    let named = with("project(':a').name = 'z'");
    assert!(!named.contains("b=r:b@3 "), "{named}");
}

/// A loop applies a script to one project after the other.
#[test]
fn a_loop_applies_a_script_in_the_order_of_the_projects() {
    let of_b = |a: &str, b: &str| {
        let mut all = files("subprojects { apply from: 'own.gradle' }", "");
        all.push(("a/own.gradle".into(), format!("{a}\n")));
        all.push(("b/own.gradle".into(), format!("{b}\n")));
        all.push(("a/c/own.gradle".into(), String::new()));
        let all = of(&all);
        let b = all
            .split(' ')
            .find(|n| n.starts_with("b="))
            .map(str::to_string);
        b.unwrap_or(all)
    };
    assert_eq!(
        of_b("project(':b').version = '2'", "version = '3'"),
        "b=r:b@3"
    );
    assert_eq!(of_b("project(':b').version = '2'", ""), "b=r:b@2");
}
