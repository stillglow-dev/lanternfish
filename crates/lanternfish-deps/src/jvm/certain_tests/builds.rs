//! Gradle: folders that several builds can have, the order in which projects
//! are evaluated, and blocks for projects without a script.
//!
//! What is right was measured with Gradle 7.6, 8.14 and 9.2, save where a
//! comment says otherwise.

use super::placed::build;
use super::*;

const C: &str = "a/c/build.gradle";
const PROPS: (&str, &str) = ("gradle.properties", "va=1\n");

/// The value that the row of `org.ex:left` has in the module of `script`.
fn at(all: &[(&'static str, &str)], script: &'static str) -> Option<String> {
    both(&build(all), script)
}

/// The same for the row alone: a block for other projects has no fact.
fn row_at(all: &[(&'static str, &str)], script: &str) -> Option<String> {
    row(&build(all), script, LEFT)
}

/// `a` has a settings script, and `:a:c` is a project of the build above all
/// the same. What the script of `a` gives other projects counts there.
#[test]
fn a_script_in_a_build_of_its_own_counts_for_the_build_above() {
    let of = |settings: &str, inner: &str, a: &str| {
        at(
            &[
                ("settings.gradle", settings),
                PROPS,
                ("a/settings.gradle", inner),
                ("a/build.gradle", a),
                (C, USES),
            ],
            C,
        )
    };
    let include = "include 'a:c'\n";
    // Gradle has 2 for these.
    for a in [
        "subprojects { ext.va = '2' }",
        "allprojects { ext.va = '2' }",
        "project(':a:c').ext.va = '2'",
        "subprojects.each { it.ext.va = '2' }",
    ] {
        assert_eq!(of(include, "", a), None, "{a}");
    }
    // It gives the same, or another name, or its own project alone.
    for a in [
        "",
        "subprojects { ext.va = '1' }",
        "subprojects { ext.vb = '2' }",
        "ext.va = '2'",
    ] {
        assert_eq!(of(include, "", a).as_deref(), Some("1"), "{a}");
    }
    // Both builds have `a/c`.
    assert_eq!(of(include, "include 'c'\n", ""), None);
    assert_eq!(of(include, "['c'].each { include it }\n", ""), None);
    assert_eq!(of(include, "f()\ninclude names\n", ""), None);
    assert_eq!(
        of(include, "include 'd'\n", "").as_deref(),
        Some("1"),
        "another folder of the inner build"
    );
}

/// An `include` that is not read can name a folder of a build below.
#[test]
fn an_include_that_is_not_read_can_reach_into_a_build_below() {
    const F: &str = "b/f/build.gradle";
    let of = |settings: &str, more: &[(&'static str, &str)]| {
        let mut all = vec![
            ("settings.gradle", settings),
            PROPS,
            ("b/settings.gradle", "include 'a'\n"),
            ("b/gradle.properties", "va=2\n"),
            (F, USES),
        ];
        all.extend(more);
        at(&all, F)
    };
    // A loop over plain strings is read. Gradle has 1 here.
    for s in [
        "['b', 'b:f'].each { include it }",
        "['b', 'b:f'].each { n -> include n }",
        "['b', 'b:f',].each { include it }",
        "for (n in ['b', 'b:f']) { include n }",
        "include(['b', 'b:f'] as String[])",
        "include(*['b', 'b:f'])",
        "['b', 'b:f'].forEach { settings.include it }",
    ] {
        assert_eq!(of(&format!("{s}\n"), &[]).as_deref(), Some("1"), "{s}");
    }
    // None of these is. Gradle has 1 for each.
    for s in [
        "def all = ['b', 'b:f']\nall.each { include it }",
        "['b', 'f'].each { n -> n = n == 'f' ? 'b:f' : n; include n }",
        "['b:f'].each { x -> ['b:f'].collect { it }.each { include it } }",
        "['b:' + 'f'].each { include it }",
        "f('b', ['b:f']).each { include it }",
        "['f'].each { include \"b:$it\" }",
        "for (n in ['b', 'b:f']) include n",
        "if (x) for (n in ['b', 'b:f']) { include n }",
        "if (x) { for (n in ['b', 'b:f']) { include n } }",
    ] {
        assert_eq!(of(&format!("{s}\n"), &[]), None, "{s}");
    }
    // One that is for another folder, whatever it stands for.
    let other = "['f'].each { include \"c:$it\" }\n";
    assert_eq!(of(other, &[]).as_deref(), Some("2"));
    // An included build is one of its own, and so is the build logic.
    let own = "includeBuild 'b'\nall.each { include it }\n";
    assert_eq!(of(own, &[]).as_deref(), Some("2"));
    let logic = build(&[
        ("settings.gradle", "all.each { include it }\n"),
        PROPS,
        ("buildSrc/settings.gradle", "include 'x'\n"),
        ("buildSrc/gradle.properties", "va=2\n"),
        ("buildSrc/x/build.gradle", USES),
    ]);
    let of_logic = both(&logic, "buildSrc/x/build.gradle");
    assert_eq!(of_logic.as_deref(), Some("2"));
    // The project in the folder of the settings is one of both, too.
    let root = [
        ("settings.gradle", "all.each { include it }\n"),
        PROPS,
        ("b/settings.gradle", ""),
        ("b/gradle.properties", "va=2\n"),
        ("b/build.gradle", USES),
    ];
    assert_eq!(at(&root, "b/build.gradle"), None);
}

/// A statement that need not run leaves the folder to the build below.
#[test]
fn an_include_behind_a_branch_can_leave_a_folder_to_the_build_below() {
    let of = |settings: &str| {
        at(
            &[
                ("settings.gradle", settings),
                PROPS,
                ("a/settings.gradle", "include 'b'\n"),
                ("a/gradle.properties", "va=2\n"),
                (C, USES),
            ],
            C,
        )
    };
    assert_eq!(of("include 'a:c'\n").as_deref(), Some("1"));
    assert_eq!(of("if (x) include 'a:c'\n"), None);
    assert_eq!(of("if (x) { include 'a:c' }\n"), None);
    let twice = of("if (x) { include 'a:c' }\ninclude 'a:c'\n");
    assert_eq!(twice.as_deref(), Some("1"));
    let twice = of("include 'a:c'\nif (x) { include 'a:c' }\n");
    assert_eq!(twice.as_deref(), Some("1"));
}

/// A script works on the build of the project that applies it, wherever it
/// lies. Gradle has 2 for these.
#[test]
fn a_script_of_another_build_counts_where_it_is_applied() {
    let of = |root: &str, more: &[(&'static str, &str)]| {
        let mut all = vec![
            ("settings.gradle", "include 'a'\n"),
            PROPS,
            ("build.gradle", root),
            ("b/settings.gradle", ""),
            ("b/g.gradle", "subprojects { ext.va = '2' }\n"),
            (A, USES),
        ];
        all.extend(more);
        at(&all, A)
    };
    let two = of("apply from: 'b/g.gradle'\n", &[]);
    assert_eq!(two.as_deref(), Some("2"));
    let through = ("h.gradle", "apply from: 'b/g.gradle'\n");
    let two = of("apply from: 'h.gradle'\n", &[through]);
    assert_eq!(two.as_deref(), Some("2"));
    assert_eq!(of("", &[]).as_deref(), Some("1"));
}

/// A row of the root script for projects that have no script is for these,
/// and a property file comes before what their parent sets.
#[test]
fn a_block_for_projects_without_a_script_has_their_values() {
    let of = |root: &str, more: &[(&'static str, &str)]| {
        let settings = ("settings.gradle", "include 'a', 'a:c'\n");
        let mut all = vec![settings, ("build.gradle", root)];
        all.extend(more);
        row_at(&all, "build.gradle")
    };
    let block = |before: &str, inner: &str| {
        format!("{before}\nsubprojects {{ {inner}\ndependencies {{ api \"org.ex:left:$va\" }} }}\n")
    };
    let seven = block("ext.va = '7'", "");
    assert_eq!(of(&seven, &[PROPS]).as_deref(), Some("1"));
    assert_eq!(of(&seven, &[]).as_deref(), Some("7"));
    let configure = seven.replace("subprojects {", "configure(subprojects) {");
    assert_eq!(of(&configure, &[PROPS]).as_deref(), Some("1"));
    // One of them can have a property file, which is not said here.
    let own = ("a/gradle.properties", "va=3\n");
    assert_eq!(of(&seven, &[PROPS, own]), None);
    assert_eq!(of(&seven, &[own]), None);
    let other = ("a/gradle.properties", "vb=3\n");
    assert_eq!(of(&seven, &[PROPS, other]).as_deref(), Some("1"));
    // What the block gives them itself stands above all files.
    let eight = block("ext.va = '7'", "ext.va = '8'");
    assert_eq!(of(&eight, &[PROPS, own]).as_deref(), Some("8"));
    let late = "subprojects { dependencies { api \"org.ex:left:$va\" }\next.va = '8' }\n";
    assert_eq!(of(late, &[PROPS]), None);
    // A variable of the script, and the property of the root by its name.
    let local = block("def va = '7'", "");
    assert_eq!(of(&local, &[PROPS]).as_deref(), Some("7"));
    let named = seven.replace("$va", "${rootProject.va}");
    assert_eq!(of(&named, &[PROPS]).as_deref(), Some("7"));
    // The root itself has its own value.
    let all = seven.replace("subprojects {", "allprojects {");
    assert_eq!(of(&all, &[PROPS]).as_deref(), Some("7"));
    // The version of the root is not theirs.
    let version = "version = '7'\nsubprojects { dependencies { api \"org.ex:left:$version\" } }\n";
    assert_eq!(of(version, &[]), None);
    let late = "subprojects { dependencies { api \"org.ex:left:$version\" }\nversion = '5' }\n";
    assert_eq!(of(late, &[]), None);
    let first = "subprojects { version = '5'\ndependencies { api \"org.ex:left:$version\" } }\n";
    assert_eq!(of(first, &[]).as_deref(), Some("5"));
    let five = ("gradle.properties", "version=5\n");
    assert_eq!(of(version, &[five]).as_deref(), Some("5"));
}

/// The same for the script of a project in between.
#[test]
fn a_block_of_a_project_in_between_is_for_those_below_it() {
    let of = |script: &str| {
        row_at(
            &[
                ("settings.gradle", "include 'a', 'a:c'\n"),
                PROPS,
                (A, script),
            ],
            A,
        )
    };
    let uses = "dependencies { api \"org.ex:left:$va\" }";
    // Gradle has 1 for `:a:c`, and nothing for `:a`.
    let block = format!("ext.va = '7'\nsubprojects {{ {uses} }}\n");
    assert_ne!(of(&block).as_deref(), Some("7"));
    let own = format!("ext.va = '7'\n{uses}\n");
    assert_eq!(of(&own).as_deref(), Some("7"));
}

/// `project(':a') { ... }` declares something for that project.
#[test]
fn a_block_for_one_project_has_the_values_of_that() {
    let of = |root: &str, more: &[(&'static str, &str)]| {
        let mut all = vec![
            ("settings.gradle", "include 'a', 'b'\n"),
            PROPS,
            ("build.gradle", root),
        ];
        all.extend(more);
        at(&all, "build.gradle")
    };
    let block =
        |of: &str| format!("ext.va = '7'\n{of} {{ dependencies {{ api \"org.ex:left:$va\" }} }}\n");
    let one = block("project(':a')");
    assert_eq!(of(&one, &[]).as_deref(), Some("1"));
    let four = ("a/gradle.properties", "va=4\n");
    // Nothing is known of a project without a script.
    assert_eq!(of(&one, &[four]), None);
    // One that has a script has the row, and no build fact says it of the root.
    let files = |root: String| -> Files<'static> {
        let all = [
            ("settings.gradle", "include 'a', 'b'\n".into()),
            ("gradle.properties", "va=1\n".into()),
            ("a/gradle.properties", "va=4\n".into()),
            (A, String::new()),
            ("build.gradle", root),
        ];
        all.into()
    };
    let there = files(one.clone());
    assert_eq!(row(&there, A, LEFT).as_deref(), Some("4"));
    assert_eq!(fact(&there, "build.gradle", LEFT), None);
    assert_eq!(of(&block("project(':b')"), &[four, (A, "")]), None);
    // It is the root itself, with 7.
    let away = block("project(path)");
    assert_eq!(of(&away, &[]).as_deref(), Some("7"));
    assert_eq!(of(&away, &[four]).as_deref(), Some("7"));
    assert_eq!(of(&block("project(':')"), &[]).as_deref(), Some("7"));
}

/// A project that the root script has evaluated does not have what the script
/// gives others after that. Gradle has 1 for `:a` in the first ones.
#[test]
fn a_value_that_comes_after_an_evaluation_is_not_certain() {
    let of = |root: &str, more: &[(&'static str, &str)]| {
        let mut all = vec![
            ("settings.gradle", "include 'a', 'b'\n"),
            PROPS,
            ("build.gradle", root),
            (A, USES),
        ];
        all.extend(more);
        at(&all, A)
    };
    const GIVES: &str = "subprojects { ext.va = '2' }";
    let turns = [
        "evaluationDependsOn(':a')",
        "evaluationDependsOnChildren()",
        "project(':a').evaluate()",
        "subprojects { evaluationDependsOn(':a') }",
    ];
    for turn in turns {
        assert_eq!(of(&format!("{turn}\n{GIVES}\n"), &[]), None, "{turn}");
        let after = of(&format!("{GIVES}\n{turn}\n"), &[]);
        assert_eq!(after.as_deref(), Some("2"), "{turn}");
    }
    // In one block, the second project gets its value too late.
    let block = "subprojects { ext.va = '2'\nevaluationDependsOn(':b') }\n";
    assert_eq!(of(block, &[]), None);
    // By a script that is applied, by one that that applies, by a convention
    // script and by a class.
    let by = "apply from: 'g.gradle'\nsubprojects { ext.va = '2' }\n";
    let turn = "evaluationDependsOn(':a')\n";
    assert_eq!(of(by, &[("g.gradle", turn)]), None);
    assert_eq!(of(by, &[("g.gradle", "")]).as_deref(), Some("2"));
    let two = [("g.gradle", "apply from: 'h.gradle'\n"), ("h.gradle", turn)];
    assert_eq!(of(by, &two), None);
    let by = "plugins { id 'conv' }\nsubprojects { ext.va = '2' }\n";
    let conv = "buildSrc/src/main/groovy/conv.gradle";
    assert_eq!(of(by, &[(conv, turn)]), None);
    assert_eq!(of(by, &[(conv, "")]).as_deref(), Some("2"));
    let class = "class V implements Plugin<Project> { void apply(Project p) { p.evaluationDependsOn(':a') } }\n";
    let by = "apply plugin: V\nsubprojects { ext.va = '2' }\n";
    let path = "buildSrc/src/main/groovy/V.groovy";
    assert_eq!(of(by, &[(path, class)]), None);
}

/// `x.evaluate()` does not evaluate the projects above `x` first. Gradle has
/// 1 for `:b:c`.
#[test]
fn a_project_can_be_evaluated_before_its_parent() {
    const BC: &str = "b/c/build.gradle";
    let of = |a: &str| {
        at(
            &[
                ("settings.gradle", "include 'a', 'b:c'\n"),
                PROPS,
                (A, a),
                ("b/build.gradle", "ext.va = '5'\n"),
                (BC, "dependencies { api \"org.ex:left:${parent.va}\" }\n"),
            ],
            BC,
        )
    };
    assert_eq!(of("project(':b:c').evaluate()\n"), None);
    assert_eq!(of("evaluationDependsOn(':b:c')\n").as_deref(), Some("5"));
    assert_eq!(of("def evaluate = 1\n").as_deref(), Some("5"));
}

/// The catalog of a project is that of its build, also when a folder above
/// it has another one.
#[test]
fn a_project_has_the_catalog_of_its_build() {
    let two = CATALOG.replace("'1'", "'2'");
    let of = |settings: &str, more: &[(&'static str, &str)]| {
        let mut all = vec![
            ("settings.gradle", settings),
            ("gradle/libs.versions.toml", CATALOG),
            ("a/gradle/libs.versions.toml", &two),
            (C, "dependencies { api libs.left }\n"),
        ];
        all.extend(more);
        at(&all, C)
    };
    assert_eq!(of("include 'a:c'\n", &[]).as_deref(), Some("1"));
    let inner = ("a/settings.gradle", "");
    assert_eq!(of("include 'a:c'\n", &[inner]).as_deref(), Some("1"));
    // The settings name another project only.
    assert_eq!(of("include 'b'\n", &[]), None);
    let inner = ("a/settings.gradle", "include 'c'\n");
    assert_eq!(of("include 'b'\n", &[inner]).as_deref(), Some("2"));
    // Without settings above, the folder with the catalog is the build.
    let alone = build(&[
        ("a/gradle/libs.versions.toml", &two),
        (C, "dependencies { api libs.left }\n"),
    ]);
    assert_eq!(both(&alone, C).as_deref(), Some("2"));
}

/// A project that gives a name by its script and by those it applies is one
/// project, and another one counts beside it.
#[test]
fn a_project_that_gives_a_name_often_hides_no_other_one() {
    let moves = "include 'z'\nfor (n in [':p:c']) { project(n).projectDir = file('x/a') }";
    let of = |z: &str| {
        let own = format!("{USES}apply from: 'g.gradle'\napply from: 'h.gradle'\next.va = '1'\n");
        let one = "ext.va = '1'\n";
        both(
            &moved(
                moves,
                &[
                    ("build.gradle", one),
                    ("p/build.gradle", ""),
                    ("q/build.gradle", ""),
                    ("x/a/g.gradle", one),
                    ("x/a/h.gradle", one),
                    (MOVED, &own),
                    ("z/build.gradle", z),
                ],
            ),
            MOVED,
        )
    };
    assert_eq!(of("").as_deref(), Some("1"));
    assert_eq!(of("ext.va = '2'\n"), None);
}

/// A folder of another build that the settings name counts with its property
/// file, also when it has no script.
#[test]
fn a_property_file_of_another_build_can_be_that_of_a_parent() {
    let branch = "if (false) project(':p:c').projectDir = file('x/a')\nelse project(':q:c').projectDir = file('x/a')\n";
    let of = |props: &str, script: &str| {
        let settings =
            format!("include 'p:c', 'q:c'\nproject(':q').projectDir = file('m/one')\n{branch}");
        let files = build(&[
            ("settings.gradle", &settings),
            ("build.gradle", "ext.va = '4'\n"),
            ("m/settings.gradle", "include 'one'\n"),
            ("m/one/gradle.properties", props),
            ("m/one/build.gradle", script),
            (MOVED, USES),
        ]);
        both(&files, MOVED)
    };
    assert_eq!(of("va=9\n", ""), None);
    assert_eq!(of("vb=9\n", "").as_deref(), Some("4"));
    assert_eq!(of("vb=9\n", "ext.va = '9'\n"), None);
}

/// Only so many names of folders of other builds are looked at. Behind that
/// nothing is certain.
#[test]
fn past_the_budget_for_names_nothing_is_certain() {
    let branch = "if (false) project(':p:c').projectDir = file('x/a')\nelse project(':q:c').projectDir = file('x/a')\n";
    let of = |names: usize| {
        let settings =
            format!("include 'p:c', 'q:c'\nproject(':q').projectDir = file('m/one')\n{branch}");
        let props: String = (0..names).map(|i| format!("n{i}=1\n")).collect();
        let files = build(&[
            ("settings.gradle", &settings),
            ("build.gradle", "ext.va = '4'\n"),
            ("m/settings.gradle", "include 'one'\n"),
            ("m/one/gradle.properties", &props),
            (MOVED, USES),
        ]);
        row(&files, MOVED, LEFT)
    };
    assert_eq!(of(1000).as_deref(), Some("4"));
    assert_eq!(of(crate::jvm::gradle::MAX_GIVEN), None);
}

/// The script that a project applies itself runs with the project, and what
/// the root applies to it runs with the root. By that, what is in between has
/// run or not.
#[test]
fn a_script_runs_with_the_project_that_applies_it() {
    const B: &str = "a/b/build.gradle";
    let of = |root: &str, b: &str| {
        let files = build(&[
            ("settings.gradle", "include 'a', 'a:b'\n"),
            ("build.gradle", &format!("ext.va = '1'\n{root}\n")),
            (A, "ext.va = '9'\n"),
            (B, b),
            ("buildSrc/src/main/groovy/c.gradle", USES),
        ]);
        row(&files, B, LEFT)
    };
    let by = "apply plugin: 'c'";
    let all = format!("subprojects {{ {by} }}");
    assert_eq!(of("", by).as_deref(), Some("9"));
    assert_eq!(of(&all, ""), None);
    // Both do: the first is the root.
    assert_eq!(of(&all, by).as_deref(), Some("9"));
}

/// The folders that a project can have: by a statement, by one that need not
/// run beside its usual one, and by a template beside both.
#[test]
fn each_folder_that_a_parent_can_have_counts() {
    let of = |moves: &str, more: &[(&'static str, &str)]| {
        let settings = format!("include 'p', 'p:c'\n{moves}\n");
        let mut all = vec![
            ("settings.gradle", settings.as_str()),
            ("build.gradle", "ext.va = '1'\n"),
            ("p/c/build.gradle", USES),
        ];
        all.extend(more);
        at(&all, "p/c/build.gradle")
    };
    let nine = |p: &'static str| [(p, "va=9\n")];
    // The usual folder, when the statement need not run.
    let maybe = "if (x) project(':p').projectDir = file('m')";
    assert_eq!(of(maybe, &nine("p/gradle.properties")), None);
    assert_eq!(of(maybe, &nine("m/gradle.properties")), None);
    assert_eq!(
        of(maybe, &nine("n/gradle.properties")).as_deref(),
        Some("1")
    );
    // Not the usual one, when it does.
    let sure = "project(':p').projectDir = file('m')";
    assert_eq!(of(sure, &nine("p/gradle.properties")).as_deref(), Some("1"));
    // A template beside a statement: one more.
    let two = "project(':p').projectDir = file('m')\n['p'].each { n -> project(\":$n\").projectDir = file(\"k/$n\") }";
    assert_eq!(of(two, &nine("k/p/gradle.properties")), None);
    assert_eq!(of(two, &nine("m/gradle.properties")), None);
    assert_eq!(
        of(two, &nine("k/q/gradle.properties")).as_deref(),
        Some("1")
    );
    // The same folder twice is one.
    let same = "project(':p').projectDir = file('k/p')\n['p'].each { n -> project(\":$n\").projectDir = file(\"k/$n\") }";
    assert_eq!(
        of(same, &nine("k/p/gradle.properties")).as_deref(),
        Some("9")
    );
    // More than are kept: it can be any.
    let many = |n: usize| -> String {
        let all = (0..n).map(|i| format!("if (x) project(':p').projectDir = file('m{i}')\n"));
        all.collect()
    };
    let far = nine("z/gradle.properties");
    assert_eq!(of(&many(7), &far).as_deref(), Some("1"));
    assert_eq!(of(&many(8), &far), None);
    // Seven of these, the usual one and that of a template are more than are
    // kept, and the last one can be the right one.
    let template = "['p'].each { n -> project(\":$n\").projectDir = file(\"k/$n\") }\n";
    let last = nine("k/p/gradle.properties");
    assert_eq!(of(&(many(7) + template), &last), None);
    // A folder outside of the repository.
    let out = "project(':p').projectDir = file('../../m')";
    assert_eq!(of(out, &far), None);
}

/// A project that only a template names can be in its usual folder.
#[test]
fn a_template_need_not_move_the_project_that_it_fits() {
    const XC: &str = "x-p/c/build.gradle";
    let of = |moves: &str, more: (&'static str, &str)| {
        let settings = format!("names.each {{ n -> include \"x-$n:c\" }}\n{moves}\n");
        at(
            &[
                ("settings.gradle", &settings),
                ("build.gradle", "ext.va = '1'\n"),
                (XC, USES),
                more,
            ],
            XC,
        )
    };
    let moves = "names.each { n -> project(\":x-$n\").projectDir = file(\"m/$n\") }";
    let (there, usual) = ("m/p/gradle.properties", "x-p/gradle.properties");
    assert_eq!(of(moves, (there, "va=9\n")), None);
    assert_eq!(of(moves, (usual, "va=9\n")), None);
    assert_eq!(of(moves, (there, "vb=9\n")).as_deref(), Some("1"));
    assert_eq!(of("", (usual, "va=9\n")).as_deref(), Some("9"));
    // The project by its name.
    let named = |settings: &str| {
        at(
            &[
                ("settings.gradle", settings),
                ("m/p/build.gradle", "ext.va = '9'\n"),
                (
                    "q/build.gradle",
                    "dependencies { api \"org.ex:left:${project(':x-p').va}\" }\n",
                ),
            ],
            "q/build.gradle",
        )
    };
    let all = format!("include 'q'\nnames.each {{ n -> include \"x-$n\" }}\n{moves}\n");
    assert_eq!(named(&all), None);
    let one = "include 'q', 'x-p'\nproject(':x-p').projectDir = file('m/p')\n";
    assert_eq!(named(one).as_deref(), Some("9"));
}

/// A build two levels above can move a project into this one.
#[test]
fn a_build_further_up_can_move_a_project_here() {
    let of = |outer: &str, inner: &str| {
        at(
            &[
                ("settings.gradle", outer),
                PROPS,
                ("m/settings.gradle", inner),
                ("m/n/settings.gradle", "include 'one'\n"),
                ("m/n/gradle.properties", "va=4\n"),
                ("m/n/one/build.gradle", USES),
            ],
            "m/n/one/build.gradle",
        )
    };
    let code = "for (n in [':p']) { project(n).projectDir = file(d) }\n";
    assert_eq!(of("", "").as_deref(), Some("4"));
    assert_eq!(of(code, ""), None);
    assert_eq!(of("", code), None);
}

/// Of two scripts for one folder, the one whose project is known is found.
#[test]
fn a_folder_is_that_of_the_project_that_is_known() {
    let files = build(&[
        ("settings.gradle", "include 'p', 'p:c'\n"),
        PROPS,
        ("p/build.gradle", "ext.vb = '2'\n"),
        ("p/build.gradle.kts", "extra[\"vb\"] = \"3\"\n"),
        (
            "p/c/build.gradle",
            "dependencies { api \"org.ex:left:$va\" }\n",
        ),
    ]);
    assert_eq!(both(&files, "p/c/build.gradle").as_deref(), Some("1"));
}

/// The same in Kotlin, where a name alone is a variable of the script.
#[test]
fn a_block_of_kotlin_for_other_projects_has_their_properties() {
    let of = |settings: &str, root: &str| {
        row_at(
            &[
                ("settings.gradle.kts", settings),
                PROPS,
                ("build.gradle.kts", root),
            ],
            "build.gradle.kts",
        )
    };
    let block = |before: &str, value: &str| {
        let uses = format!("\"api\"(\"org.ex:left:{value}\")");
        format!("{before}\nsubprojects {{ dependencies {{ {uses} }} }}\n")
    };
    let sets = "extra[\"va\"] = \"7\"";
    for (before, value, want) in [
        (sets, "${property(\"va\")}", Some("1")),
        (sets, "${project.property(\"va\")}", Some("1")),
        (sets, "${rootProject.extra[\"va\"]}", Some("7")),
        ("val va by extra(\"7\")", "$va", Some("7")),
        ("val va = \"7\"", "$va", Some("7")),
        ("version = \"7\"", "$version", None),
    ] {
        let of = of("include(\"a\")\n", &block(before, value));
        assert_eq!(of.as_deref(), want, "{before} {value}");
    }
    // The loops over a list.
    let f = |settings: &str| {
        at(
            &[
                ("settings.gradle.kts", settings),
                PROPS,
                ("b/settings.gradle.kts", "include(\"a\")\n"),
                ("b/gradle.properties", "va=2\n"),
                (
                    "b/f/build.gradle.kts",
                    "dependencies { api(\"org.ex:left:${property(\"va\")}\") }\n",
                ),
            ],
            "b/f/build.gradle.kts",
        )
    };
    let list = "listOf(\"b\", \"b:f\")";
    let each = format!("{list}.forEach {{ include(it) }}\n");
    assert_eq!(f(&each).as_deref(), Some("1"));
    let each = format!("for (n in {list}) {{ include(n) }}\n");
    assert_eq!(f(&each).as_deref(), Some("1"));
    let named = format!("val all = {list}\nall.forEach {{ include(it) }}\n");
    assert_eq!(f(&named), None);
}

/// The work grows with the settings, however many statements a loop has.
#[test]
fn a_loop_with_many_statements_takes_work_like_its_length() {
    use crate::work::steps_of;
    let steps = |n: usize| {
        let list: Vec<String> = (0..n).map(|i| format!("'p{i}'")).collect();
        let body = "include it\n".repeat(n);
        let settings = format!("[{}].each {{ {body} }}\n", list.join(", "));
        let files = [("settings.gradle".to_string(), settings)];
        steps_of(|| {
            parse_all(&files, &[]);
        })
    };
    let of = [1000, 2000, 4000].map(steps);
    assert!(of.windows(2).all(|w| w[1] < w[0] * 5 / 2), "{of:?}");
}

/// `buildSrc` is a build of its own without a settings script, and so is a folder
/// that `includeBuild` names: what the root script gives other projects is not for
/// them. Measured with Gradle 7.6, 8.14 and 9.2.
#[test]
fn the_build_logic_has_no_rows_of_the_root_script() {
    let has = |settings: &str, block: &str, script: &'static str| {
        let files = [
            ("settings.gradle", settings.to_string()),
            ("build.gradle", format!("{block}\n")),
            ("gradle.properties", "va=1\n".to_string()),
            ("a/build.gradle", String::new()),
            (script, "dependencies { api 'org.ex:own:1' }\n".to_string()),
        ];
        let files: Vec<_> = files.map(|(p, t)| (p.to_string(), t)).into();
        let out = parse_all(&files, &[]);
        let dir = crate::parser::dirname(script);
        let rows = |dir: &str| {
            let of = out.dependencies.iter().filter(|d| {
                let m = &out.modules[d.module.0 as usize];
                m.path == dir
            });
            let mut all: Vec<_> = of.map(|d| d.coordinate.name.clone()).collect();
            all.sort();
            all.join(" ")
        };
        [rows(""), rows("a"), rows(dir)]
    };
    let below = "subprojects { dependencies { api 'org.ex:left:1' } }";
    let all = "allprojects { dependencies { api 'org.ex:left:1' } }";
    let (left, own, both) = (LEFT, "org.ex:own", "org.ex:left org.ex:own");
    let include = "include 'a'\n";
    let with = |more: &str| format!("{include}{more}\n");
    for (settings, block, script, want) in [
        (with(""), below, "buildSrc/build.gradle", ["", left, own]),
        (with(""), all, "buildSrc/build.gradle", [left, left, own]),
        // Not even one of the build that it stands in.
        (with(""), below, "buildSrc/x/build.gradle", ["", left, own]),
        (with(""), below, "a/buildSrc/build.gradle", ["", left, own]),
        (
            with("includeBuild 'tools'"),
            below,
            "tools/build.gradle",
            ["", left, own],
        ),
        // A project like any other.
        (
            with("include 'tools'"),
            below,
            "tools/build.gradle",
            ["", left, both],
        ),
        (
            with("include 'build-logic'"),
            below,
            "build-logic/build.gradle",
            ["", left, both],
        ),
    ] {
        assert_eq!(
            has(&settings, block, script),
            want,
            "{settings} {block} {script}"
        );
    }
    // The root keeps the rows when no other project is there, which Gradle then
    // gives to none.
    let files = [
        ("settings.gradle", String::new()),
        ("build.gradle", below.to_string()),
        ("buildSrc/build.gradle", String::new()),
    ];
    assert_eq!(
        row_of(&files.to_vec(), "build.gradle", LEFT),
        (Some("1".into()), true)
    );
    // It has the values of its own folder alone.
    let own = |settings: &str, more: &[(&'static str, &str)]| {
        let mut files = vec![
            ("settings.gradle", format!("{include}{settings}")),
            ("build.gradle", "subprojects { ext.va = '4' }\n".to_string()),
            ("gradle.properties", "va=1\n".to_string()),
            ("buildSrc/build.gradle", USES.to_string()),
        ];
        files.extend(more.iter().map(|(p, t)| (*p, t.to_string())));
        super::both(&files, "buildSrc/build.gradle")
    };
    assert_eq!(own("", &[]), None);
    let seven = ("buildSrc/gradle.properties", "va=7\n");
    assert_eq!(own("", &[seven]).as_deref(), Some("7"));
    // Code of the settings that is not read can move a project there.
    let by = (
        "m.gradle",
        "project(':a').projectDir = new File(rootDir, x)\n",
    );
    assert_eq!(own("apply from: 'm.gradle'\n", &[seven, by]), None);
    // No settings are here, and those of a build in another folder can.
    let alone = |more: &[(&'static str, &str)]| {
        let mut files = vec![("buildSrc/build.gradle", USES.to_string())];
        let more = more.iter().chain([&seven]);
        files.extend(more.map(|(p, t)| (*p, t.to_string())));
        super::both(&files, "buildSrc/build.gradle")
    };
    assert_eq!(alone(&[]).as_deref(), Some("7"));
    let far = "include 'p'\nproject(':p').projectDir = file(\"../${n}\")\n";
    assert_eq!(alone(&[("x/settings.gradle", far)]), None);
}
