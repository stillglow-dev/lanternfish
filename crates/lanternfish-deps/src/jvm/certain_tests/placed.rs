//! Gradle: the values of a project whose folder the settings give it, and of
//! the projects below that.

use super::*;

/// The files `all`.
pub(super) fn build(all: &[(&'static str, &str)]) -> Files<'static> {
    all.iter().map(|(p, t)| (*p, (*t).to_string())).collect()
}

/// `files` with the text `t` for `p`.
fn with(files: &Files<'static>, p: &'static str, t: &str) -> Files<'static> {
    let mut out = files.clone();
    out.retain(|(q, _)| *q != p);
    out.push((p, t.to_string()));
    out
}

/// The path of a script is a guess when code that is not read moves
/// projects, and then the folder of that path is not the folder of the
/// script. Gradle has 1 for `a` here, which is the project `:x`.
#[test]
fn a_script_has_the_property_file_of_its_own_folder() {
    let files = build(&[
        (
            "settings.gradle",
            "include 'a', 'x'\nproject(':a').projectDir = file('b')\ndef d = 'a'\nproject(':x').projectDir = file(d)\n",
        ),
        ("gradle.properties", "va=1\n"),
        (A, USES),
        ("b/build.gradle", USES),
        ("b/gradle.properties", "va=9\n"),
    ]);
    assert_eq!(both(&files, A).as_deref(), Some("1"));
    assert_eq!(both(&files, "b/build.gradle").as_deref(), Some("9"));
    let own = with(&files, "a/gradle.properties", "va=5\n");
    assert_eq!(both(&own, A).as_deref(), Some("5"));
    // Without a value of the root, that of `:a` can be one of a parent.
    let none = with(&files, "gradle.properties", "vb=1\n");
    let none = with(&none, "build.gradle", "ext.va = '1'\n");
    assert_eq!(both(&none, A), None);
    let other = with(&none, "b/gradle.properties", "vb=9\n");
    assert_eq!(both(&other, A).as_deref(), Some("1"));
}

/// A parent has the folder that the settings give it, with a script there or
/// without.
#[test]
fn a_parent_gives_what_is_in_the_folder_that_it_has() {
    let files = build(&[
        (
            "settings.gradle",
            "include 'p', 'p:c'\nproject(':p').projectDir = file('m/one')\n",
        ),
        ("build.gradle", "ext.va = '1'\n"),
        ("p/c/build.gradle", USES),
        ("p/gradle.properties", "va=8\n"),
        ("m/one/gradle.properties", "va=9\n"),
    ]);
    const C: &str = "p/c/build.gradle";
    assert_eq!(both(&files, C).as_deref(), Some("9"));
    let script = with(&files, "m/one/build.gradle", "");
    assert_eq!(both(&script, C).as_deref(), Some("9"));
    let sets = with(&files, "m/one/gradle.properties", "vb=9\n");
    assert_eq!(both(&sets, C).as_deref(), Some("1"));
    let sets = with(&sets, "m/one/build.gradle", "ext.va = '7'\n");
    assert_eq!(both(&sets, C).as_deref(), Some("7"));
    // The settings of another build name the folder too, or are in it.
    for (path, text) in [
        ("m/settings.gradle", "include 'one'\n"),
        ("m/one/settings.gradle", ""),
    ] {
        let props = both(&with(&files, path, text), C);
        assert_eq!(props.as_deref(), Some("9"), "{path}");
        for of in [&script, &sets] {
            let want = if std::ptr::eq(of, &script) { "9" } else { "7" };
            let has = both(&with(of, path, text), C);
            assert_eq!(has.as_deref(), Some(want), "{path}");
        }
        // What is there does not count when it has another name.
        let other = with(&script, "m/one/gradle.properties", "vb=9\n");
        let of = both(&with(&other, path, text), C);
        assert_eq!(of.as_deref(), Some("1"), "{path}");
    }
    // It can have the one or the other folder, or any.
    for (moves, want) in [
        ("if (true) project(':p').projectDir = file('m/one')", None),
        ("if (true) project(':p').projectDir = file('p')", Some("8")),
        ("if (true) project(':p').projectDir = file('../p')", None),
        ("def d = 'm/one'\nproject(':p').projectDir = file(d)", None),
        (
            "['p'].each { n -> project(\":$n\").projectDir = file(\"m/$n\") }",
            None,
        ),
        (
            "['p'].each { n -> project(\":$n:c\").projectDir = file(\"m/$n\") }",
            Some("8"),
        ),
    ] {
        let settings = format!("include 'p', 'p:c'\n{moves}\n");
        let of = both(&with(&files, "settings.gradle", &settings), C);
        assert_eq!(of.as_deref(), want, "{moves}");
    }
}

/// `parent` is the project of one of two folders. Gradle has 9 here.
#[test]
fn a_parent_that_can_be_in_two_folders_is_not_known() {
    let of = |moves: &str| {
        let settings = format!("include 'p', 'p:c'\n{moves}\n");
        let files = build(&[
            ("settings.gradle", &settings),
            ("p/build.gradle", "ext.va = '8'\n"),
            ("m/build.gradle", "ext.va = '9'\n"),
            (
                "p/c/build.gradle",
                "dependencies { api \"org.ex:left:${parent.va}\" }\n",
            ),
        ]);
        both(&files, "p/c/build.gradle")
    };
    let to = "project(':p').projectDir = file('m')";
    assert_eq!(of(&format!("if (true) {to}")), None);
    assert_eq!(of(to).as_deref(), Some("9"));
    assert_eq!(of("").as_deref(), Some("8"));
}

/// A folder that code can give a project of the outer build is not certain
/// to be one of the build that it is in.
#[test]
fn a_build_in_a_folder_of_another_one_can_lend_it_a_project() {
    let of = |moves: &str| {
        let settings = format!("include 'p', 'q'\n{moves}\n");
        let files = build(&[
            ("settings.gradle", &settings),
            ("gradle.properties", "va=1\n"),
            ("m/settings.gradle", "include 'one'\n"),
            ("m/gradle.properties", "va=4\n"),
            ("m/one/build.gradle", USES),
            (
                "build.gradle",
                "subprojects { dependencies { api 'org.ex:mid:1' } }\n",
            ),
        ]);
        both(&files, "m/one/build.gradle")
    };
    assert_eq!(of("").as_deref(), Some("4"));
    assert_eq!(
        of("project(':p').projectDir = file('x')").as_deref(),
        Some("4")
    );
    let by_loop = "for (n in [':p']) { project(n).projectDir = file('m/one') }";
    assert_eq!(of(by_loop), None);
    // The root project is another one in each build.
    let files = build(&[
        ("settings.gradle", "include 'x'\n"),
        ("gradle.properties", "va=1\n"),
        ("build.gradle", "ext.va = '4'\n"),
        ("x/settings.gradle", ""),
        (
            "x/build.gradle",
            "ext.va = '3'\ndependencies { api \"org.ex:left:${rootProject.va}\" }\n",
        ),
    ]);
    assert_eq!(both(&files, "x/build.gradle"), None);
}

/// The block of the root script runs before the script of `:a`, so Gradle has
/// 1 for the project `:a:b` there.
#[test]
fn a_block_of_the_root_script_runs_before_the_scripts_of_the_projects() {
    const B: &str = "a/b/build.gradle";
    let sets = "ext.va = '9'\n";
    let of = |root: &str, a: &str, props: &str, b: &str| {
        let files = build(&[
            ("settings.gradle", "include 'a', 'a:b'\n"),
            ("build.gradle", &format!("ext.va = '1'\n{root}\n")),
            (A, a),
            ("a/gradle.properties", props),
            (B, b),
            ("buildSrc/src/main/groovy/c.gradle", USES),
        ]);
        row(&files, B, LEFT)
    };
    for e in ["${parent.va}", "$va", "${project.va}"] {
        let uses = format!("dependencies {{ api \"org.ex:left:{e}\" }}");
        for each in ["subprojects {", "configure(subprojects) {"] {
            let root = format!("{each} {uses} }}");
            // What `:a` sets later is not seen by it.
            let has = of(&root, sets, "", "");
            let want = (!e.starts_with("${parent")).then_some("1");
            assert_eq!(has.as_deref(), want, "{root}");
            assert_eq!(of(&root, "", "", "").as_deref(), Some("1"), "{root}");
            // A property file is read before every script.
            let nine = of(&root, "", "va=9\n", "");
            assert_eq!(nine.as_deref(), Some("9"), "{root}");
        }
        assert_eq!(of("", sets, "", &uses).as_deref(), Some("9"), "{e}");
    }
    // So does a convention script that the block applies, and not one that
    // the project applies itself.
    let by = "apply plugin: 'c'";
    assert_eq!(of("", sets, "", by).as_deref(), Some("9"));
    assert_eq!(of(&format!("subprojects {{ {by} }}"), sets, "", ""), None);
}

/// `project(':x')` is the project of that path, wherever its folder is.
#[test]
fn a_project_that_is_named_has_the_folder_that_the_settings_give_it() {
    let of = |moves: &str, uses: &str| {
        let settings = format!("include 'p', 'q', 'p:c', 'q:x'\n{moves}\n");
        let uses = format!("dependencies {{ api \"org.ex:left:${{{uses}.va}}\" }}\n");
        let files = build(&[
            ("settings.gradle", &settings),
            ("p/build.gradle", "ext.va = '2'\n"),
            ("q/build.gradle", &uses),
            ("q/x/build.gradle", "ext.va = '4'\n"),
            ("y/build.gradle", "ext.va = '3'\n"),
        ]);
        both(&files, "q/build.gradle")
    };
    let to = "project(':p').projectDir = file('y')";
    assert_eq!(of("", "project(':p')").as_deref(), Some("2"));
    assert_eq!(of(to, "project(':p')").as_deref(), Some("3"));
    assert_eq!(of(&format!("if (true) {to}"), "project(':p')"), None);
    assert_eq!(of("", "project('x')").as_deref(), Some("4"));
    // It has no script there, and `:q:x` is another one of its name.
    let gone = "include 'x'\nproject(':x').projectDir = file('z')";
    assert_eq!(of(gone, "project(':x')"), None);
}

/// A relative path starts at a project that is not known.
#[test]
fn a_relative_path_of_a_project_in_doubt_is_not_certain() {
    let moves = "include 'p:c:d', 'q:d'\nif (true) project(':p:c').projectDir = file('x/a')\nelse project(':q').projectDir = file('x/a')";
    let of = |path: &str| {
        let uses = format!("dependencies {{ api \"org.ex:left:${{project('{path}').va}}\" }}\n");
        let files = moved(
            moves,
            &[
                (MOVED, &uses),
                ("p/c/d/gradle.properties", "va=5\n"),
                ("p/c/d/build.gradle", ""),
            ],
        );
        both(&files, MOVED)
    };
    assert_eq!(of("d"), None);
    assert_eq!(of(":p:c:d").as_deref(), Some("5"));
}

/// A folder below one that a project was moved to.
#[test]
fn a_script_below_a_moved_project_has_no_certain_parent() {
    let four = ("x/build.gradle", "ext.va = '4'\n");
    let one = ("build.gradle", "ext.va = '1'\n");
    let of = |s: &str| both(&moved(s, &[four, one]), MOVED);
    assert_eq!(of("project(':q').projectDir = file('x')"), None);
    assert_eq!(
        of("project(':q').projectDir = file('y')").as_deref(),
        Some("4")
    );
}

/// A parent can be in a folder of another build, by a statement or by code
/// that is not read. Gradle has 9 for the first two.
#[test]
fn a_folder_of_another_build_can_be_that_of_a_parent() {
    let of = |settings: &str, script: &'static str| {
        let files = build(&[
            ("settings.gradle", settings),
            ("build.gradle", "ext.va = '4'\n"),
            ("m/settings.gradle", "include 'one'\n"),
            ("m/one/build.gradle", "ext.va = '9'\n"),
            (script, USES),
        ]);
        both(&files, script)
    };
    let by_code = "include 'p', 'p:c'\ndef d = 'm/one'\nproject(':p').projectDir = file(d)\n";
    assert_eq!(of(by_code, "p/c/build.gradle").as_deref(), Some("9"));
    let branch = "if (false) project(':p:c').projectDir = file('x/a')\nelse project(':q:c').projectDir = file('x/a')\n";
    let two = format!("include 'p:c', 'q:c'\nproject(':q').projectDir = file('m/one')\n{branch}");
    assert_eq!(of(&two, MOVED), None);
    let one = format!("include 'p:c', 'q:c'\n{branch}");
    assert_eq!(of(&one, MOVED).as_deref(), Some("4"));
}

/// The value that such a row shows is one that its folder or the root gives:
/// the path is a guess, and so are the projects above it.
#[test]
fn a_guess_of_the_path_gives_no_value() {
    let by_loop = "include 'x'\nfor (n in [':p:c']) { project(n).projectDir = file('x/a') }";
    let branch = "if (true) project(':p:c').projectDir = file('x/a')\nelse project(':q').projectDir = file('x/a')";
    let more = [
        ("x/build.gradle", "ext.va = '4'\n"),
        ("build.gradle", "ext.va = '1'\n"),
    ];
    for moves in [by_loop, branch] {
        let files = moved(moves, &more);
        let all = files.iter().map(|(p, t)| ((*p).to_string(), t.clone()));
        let out = parse_all(&all.collect::<Vec<_>>(), &[]);
        let mut rows = out.dependencies.iter();
        let row = rows.find(|d| d.provenance.path == MOVED).expect("a row");
        let c = row.constraint.as_ref().expect("a version");
        assert_eq!((c.raw.as_str(), c.parsed), ("1", false), "{moves}");
    }
}

/// Of a project of two builds nothing says which catalog it has.
#[test]
fn a_project_of_two_builds_has_no_certain_catalog() {
    let of = |inner: &str| {
        let files = build(&[
            ("settings.gradle", "include 'm:one'\n"),
            ("gradle/libs.versions.toml", CATALOG),
            ("m/settings.gradle", inner),
            ("m/one/build.gradle", "dependencies { api libs.left }\n"),
        ]);
        both(&files, "m/one/build.gradle")
    };
    assert_eq!(of("include 'two'\n").as_deref(), Some("1"));
    assert_eq!(of("include 'one'\n"), None);
}

/// An included build of build logic can be for every build.
#[test]
fn the_logic_of_an_included_build_can_move_the_projects_of_any() {
    let class = "class P : Plugin<Settings> { override fun apply(s: Settings) { s.project(\":p:c\").projectDir = java.io.File(\"x/a\") } }\n";
    let logic = ("build-logic/src/main/kotlin/P.kt", class);
    let own = ("build-logic/settings.gradle", "");
    let files = moved("", &[logic, own]);
    assert_eq!(both(&files, MOVED), None);
    assert!(is_noted(&files, "settings.gradle"));
    let sets = "class V : Plugin<Project> { override fun apply(p: Project) { p.rootProject.subprojects.forEach { it.extra[\"va\"] = \"2\" } } }\n";
    let mut files = gradle("", USES, "");
    assert_eq!(both(&files, A).as_deref(), Some("1"));
    files.push(("build-logic/src/main/kotlin/V.kt", sets.into()));
    files.push(("build-logic/settings.gradle", String::new()));
    assert_eq!(both(&files, A), None);
}

/// A filter by the name does not rule out a project whose name is a guess,
/// and what a script does to one project can be for that.
#[test]
fn a_project_with_a_guessed_name_gets_what_others_add() {
    let by_loop = "for (n in [':p:c']) { project(n).projectDir = file('x/a') }";
    let filter = "configure(subprojects.findAll { it.name != 'a' }) { dependencies { api 'org.ex:mid:1' } }\n";
    let kotlin = "configure(subprojects.filter { it.name != \"a\" }) { dependencies { \"api\"(\"org.ex:mid:1\") } }\n";
    let mid = |moves: &str, script: &'static str, text: &str| {
        let mut files = moved(moves, &[(script, text)]);
        if script.ends_with(".kts") {
            files.retain(|(p, _)| *p != "build.gradle");
        }
        let all = files.iter().map(|(p, t)| ((*p).to_string(), t.clone()));
        let out = parse_all(&all.collect::<Vec<_>>(), &[]);
        let mut rows = out.dependencies.iter();
        let has = rows.any(|d| {
            let m = &out.modules[d.module.0 as usize];
            m.path == "x/a" && d.coordinate.name == "org.ex:mid"
        });
        (has, is_noted(&files, MOVED))
    };
    for (script, text) in [("build.gradle", filter), ("build.gradle.kts", kotlin)] {
        let of = mid(by_loop, script, text);
        assert!(of.0 || of.1, "{script}");
    }
    assert!(mid(by_loop, "build.gradle.kts", kotlin).0);
    let one = "project(':p:c') { dependencies { api 'org.ex:mid:1' } }\n";
    for (moves, want) in [(by_loop, (true, true)), ("include 'x:a'", (false, false))] {
        let of = mid(moves, "q/build.gradle", one);
        assert_eq!(of, want, "{moves}");
    }
    // One that adds to any of them.
    let any = "rootProject.subprojects.each { it.dependencies { api 'org.ex:mid:1' } }\n";
    assert_eq!(mid("include 'x:a'", "q/build.gradle", any), (true, true));
}

/// Two backslashes at the end of a line are one, and the line ends there.
#[test]
fn an_even_number_of_backslashes_does_not_join_lines() {
    for (props, want) in [
        ("vb=x\\\\\nva=2\n", "2"),
        ("vb=x\\\\\\\\\nva=2\n", "2"),
        ("va=1\nvb=x\\\\\\\nva=2\n", "1"),
    ] {
        let files = build(&[
            ("settings.gradle", ""),
            ("gradle.properties", props),
            ("build.gradle", USES),
        ]);
        let of = both(&files, "build.gradle");
        assert_eq!(of.as_deref(), Some(want), "{props:?}");
    }
}

/// The work grows with the number of projects, however they are moved.
#[test]
fn the_folders_of_projects_take_work_like_their_number() {
    use crate::work::steps_of;
    type Settings = fn(usize) -> String;
    let kinds: [(&str, Settings); 3] = [
        ("moved", |i| {
            format!("include 'p{i}:c'\nproject(':p{i}').projectDir = file('m{i}')\n")
        }),
        ("one of many", |i| {
            format!("include 'p{i}:c'\nif (x) project(':p0').projectDir = file('m{i}')\n")
        }),
        ("by code", |i| {
            format!("include 'p{i}:c'\nproject(':p{i}').projectDir = file(d)\n")
        }),
    ];
    for (name, settings) in kinds {
        let steps = |n: usize| {
            let mut files = vec![(
                "settings.gradle".to_string(),
                (0..n).map(settings).collect(),
            )];
            for i in 0..n {
                files.push((format!("p{i}/c/build.gradle"), USES.to_string()));
                files.push((format!("m{i}/build.gradle"), format!("ext.v{i} = '1'\n")));
                files.push((format!("m{i}/settings.gradle"), "include 'x'\n".into()));
            }
            steps_of(|| {
                parse_all(&files, &[]);
            })
        };
        let of = [100, 200, 400].map(steps);
        assert!(of.windows(2).all(|w| w[1] < w[0] * 5 / 2), "{name}: {of:?}");
    }
}
