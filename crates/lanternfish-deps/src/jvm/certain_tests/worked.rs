//! Gradle: a variable is worked out once, where it is given its value, for the
//! project that this code is for.
//!
//! `va` is 1 in the root, 2 in `:a` and 3 in `:b`. What is right was measured
//! with Gradle 7.6, 8.14 and 9.2.

use super::*;
use crate::work::steps_of;

const API: &str = "dependencies { api \"org.ex:left:$v\" }";
const API_VA: &str = "dependencies { api \"org.ex:left:$va\" }";

fn build(root: &str, a: &str) -> Files<'static> {
    let mut files = gradle(&format!("{root}\n"), &format!("{a}\n"), "");
    files.push(("a/gradle.properties", "va=2\n".into()));
    files.push(("b/gradle.properties", "va=3\n".into()));
    files
}

/// Of the root script `root`; the fact says the same, when there is one: not
/// each of these blocks is read for the facts, and none is a fact of the root
/// when it is for another project.
fn root(root: &str) -> Option<String> {
    let files = build(root, "");
    let (of, own) = row_of(&files, "build.gradle", LEFT);
    let fact = fact(&files, "build.gradle", LEFT);
    assert!(
        fact.is_none() || (own && fact == of),
        "{root}: {of:?} {fact:?}"
    );
    if root.contains("\nproject(':a') {") {
        assert!(!own, "{root}");
    }
    of
}

/// The row of `:a` that a block of the root script gives it.
fn row_a(root: &str) -> Option<String> {
    row(&build(root, ""), A, LEFT)
}

fn kts(root: &str) -> Files<'static> {
    let files = build(root, "").into_iter();
    let files = files.filter(|(p, _)| *p != "g.gradle");
    files
        .map(|(p, t)| match p {
            "settings.gradle" => ("settings.gradle.kts", "include(\"a\", \"b\")\n".into()),
            "build.gradle" => ("build.gradle.kts", t),
            "a/build.gradle" => ("a/build.gradle.kts", t),
            "b/build.gradle" => ("b/build.gradle.kts", t),
            _ => (p, t),
        })
        .collect()
}

#[test]
fn a_variable_of_the_script_has_the_value_of_its_project() {
    for (def, want) in [
        ("def v = va", "1"),
        ("def v = \"$va\"", "1"),
        ("def v = project.va", "1"),
        ("def v = this.va", "1"),
        ("String v = va", "1"),
        ("def w = va\ndef v = w", "1"),
        ("ext.va = '5'\ndef v = va", "5"),
    ] {
        for block in [
            "project(':a')",
            "project(':a').with",
            "configure(project(':a'))",
        ] {
            let of = root(&format!("{def}\n{block} {{ {API} }}"));
            assert_eq!(of.as_deref(), Some(want), "{def} {block}");
        }
        for block in [
            "subprojects",
            "allprojects",
            "configure(subprojects)",
            "configure(allprojects)",
            "rootProject.subprojects",
        ] {
            let of = row_a(&format!("{def}\n{block} {{ {API} }}"));
            assert_eq!(of.as_deref(), Some(want), "{def} {block}");
        }
    }
    let map = "def m = [k: va]\nproject(':a') { dependencies { api \"org.ex:left:$m.k\" } }";
    assert_eq!(root(map).as_deref(), Some("1"));
}

/// Its value is that of the place where it stands: a later one of the
/// property is not in it.
#[test]
fn a_variable_does_not_see_what_comes_after_it() {
    let of = root(&format!(
        "def v = va\next.va = '5'\nproject(':a') {{ {API} }}"
    ));
    assert_ne!(of.as_deref(), Some("5"));
    // Not so with the version, where Gradle has `unspecified`.
    let of = root(&format!(
        "def v = version\nversion = '5'\nproject(':a') {{ {API} }}"
    ));
    assert_eq!(of.as_deref(), Some("5"));
    let of = "version = '4'\ndef v = version\nproject(':a') { version = '6'; dependencies { api \"org.ex:left:$v\" } }";
    assert_ne!(root(of).as_deref(), Some("6"));
}

#[test]
fn a_variable_in_a_block_has_the_value_of_the_project_of_the_block() {
    for root in [
        format!("subprojects {{ def v = va\n{API} }}"),
        format!("subprojects {{ def w = va\ndef v = w\n{API} }}"),
        format!("configure(subprojects) {{ def v = \"$va\"\n{API} }}"),
        format!("allprojects {{ def v = va\n{API} }}"),
        // Behind another block in it.
        format!("subprojects {{ project(':b') {{ }}\ndef v = va\n{API} }}"),
    ] {
        assert_eq!(row_a(&root).as_deref(), Some("2"), "{root}");
    }
    let with = format!("project(':a').with {{ def v = va\n{API} }}");
    assert_eq!(root(&with).as_deref(), Some("2"));
    // The outer variable is that of the root in the inner block too.
    let two = format!("def w = va\nsubprojects {{ def v = w\n{API} }}");
    assert_eq!(row_a(&two).as_deref(), Some("1"));
    // The last one that is set, which is that of the projects before it too.
    for root in [
        format!("def v\nsubprojects {{ v = va }}\nsubprojects {{ {API} }}"),
        format!("def v\nproject(':b') {{ v = va }}\nsubprojects {{ {API} }}"),
    ] {
        assert_eq!(row_a(&root).as_deref(), Some("2"), "{root}");
    }
    // Only `:b` has this one.
    let inner = format!("subprojects {{ def v = va\nproject(':b') {{ {API} }} }}");
    assert_eq!(root(&inner), None);
}

/// Which project a name is one of, in a block that is not written as usual.
#[test]
fn a_function_can_run_its_block_as_another_project() {
    for (block, want) in [
        ("project(':a').with", Some("2")),
        ("project(':a').tap", Some("2")),
        ("with(project(':a'))", Some("2")),
        ("project(':a').dependencies", Some("1")),
        ("project.with", Some("1")),
        ("rootProject.with", Some("1")),
        ("with(project)", Some("1")),
        ("with(rootProject)", Some("1")),
        ("with(project(\":$n\"))", None),
        ("with(subprojects[0])", None),
    ] {
        let api = match block.ends_with("dependencies") {
            true => "api \"org.ex:left:$va\"",
            false => API_VA,
        };
        let of = root(&format!("{block} {{ {api} }}"));
        assert_eq!(of.as_deref(), want, "{block}");
    }
    let each = |inner: &str| root(&format!("subprojects.each {{ p -> {inner} }}"));
    // Each has its own there.
    let with = format!("subprojects.each {{ p -> p.with {{ {API_VA} }} }}");
    assert_eq!(row_a(&with).as_deref(), Some("2"));
    assert_eq!(
        row(&build(&with, ""), "b/build.gradle", LEFT).as_deref(),
        Some("3")
    );
    // The first and the last one are not read.
    for (form, want) in [
        ("childProjects.a.with { X }", Some("2")),
        (
            "subprojects.findAll { it.name == 'a' }.each { p -> p.with { X } }",
            Some("2"),
        ),
        (
            "subprojects.findAll { it.name == 'a' }.each { it.tap { X } }",
            Some("2"),
        ),
        ("[project(':a')].each { q -> q.with { X } }", Some("2")),
        ("def q = project(':a')\nq.with { X }", Some("2")),
    ] {
        let of = root(&form.replace('X', API_VA));
        assert_eq!(of.as_deref(), want, "{form}");
    }
    let list = "dependencies { libs.with { api \"org.ex:left:$va\" } }";
    assert_eq!(root(list).as_deref(), Some("1"));
    let own = "p.dependencies { api \"org.ex:left:$va\" }";
    assert_eq!(each(own).as_deref(), Some("1"));
}

/// Every project can be the one of a path that is not known.
#[test]
fn a_block_for_a_computed_path_is_noted_for_all() {
    let paths = [("\":$n\"", true), ("':a'", false)].into_iter();
    let forms = paths.flat_map(|of| [("with", of), ("configure", of)]);
    for (word, (path, all)) in forms {
        let files: Vec<(String, String)> =
            build(&format!("{word}(project({path})) {{ {API_VA} }}"), "")
                .into_iter()
                .map(|(p, t)| (p.to_string(), t))
                .collect();
        let notes = crate::jvm::tests::notes_of(&files);
        // `:a` has the row when it is known to be the one.
        assert_eq!(notes.iter().any(|p| p == A), all, "{path}: {notes:?}");
        assert_eq!(notes.iter().any(|p| p == "b/build.gradle"), all, "{path}");
    }
}

/// `allprojects` of a project is not that of the build.
#[test]
fn a_block_for_the_projects_below_another_one_is_for_these() {
    // None is below `:b`, and the root script then keeps the row.
    for (block, at) in [
        ("project(':b').allprojects { X }", "b"),
        ("project(':b') { allprojects { X } }", "b"),
        ("project(':b').subprojects { X }", ""),
        ("project(':b') { configure(allprojects) { X } }", "b"),
        ("project(':b').with { configure(subprojects) { X } }", ""),
    ] {
        let files = build(&block.replace('X', API_VA), "");
        let out = parse_all(
            &files
                .iter()
                .map(|(p, t)| ((*p).to_string(), t.clone()))
                .collect::<Vec<_>>(),
            &[],
        );
        let of = |d: &crate::model::Dependency| out.modules[d.module.0 as usize].path.clone();
        let rows: Vec<_> = out.dependencies.iter().map(of).collect();
        assert_eq!(rows, [at], "{block}");
        // The value is that of `:b`.
        let (script, want) = match at {
            "" => ("build.gradle", None),
            _ => ("b/build.gradle", Some("3")),
        };
        assert_eq!(row(&files, script, LEFT).as_deref(), want, "{block}");
    }
    // From a project, `rootProject.allprojects` is for the ones beside it too.
    for (block, want) in [
        ("rootProject.allprojects", Some("2")),
        ("rootProject.subprojects", Some("2")),
        ("allprojects", Some("2")),
    ] {
        let files = build("", &format!("{block} {{ {API_VA} }}"));
        assert_eq!(row(&files, A, LEFT).as_deref(), want, "{block}");
    }
}

/// `allprojects` in `subprojects` is for each of these and those below it.
#[test]
fn a_block_for_all_in_one_for_others_leaves_the_project_out() {
    let all = format!("subprojects {{ allprojects {{ {API_VA} }} }}");
    let rows = |files: Files<'static>| {
        let files: Vec<(String, String)> =
            files.into_iter().map(|(p, t)| (p.to_string(), t)).collect();
        let out = parse_all(&files, &[]);
        let of = |d: &crate::model::Dependency| {
            let c = d.constraint.as_ref().filter(|c| c.parsed);
            let path = out.modules[d.module.0 as usize].path.clone();
            (path, c.map(|c| c.raw.clone()))
        };
        out.dependencies.iter().map(of).collect::<Vec<_>>()
    };
    let (a, b) = (
        ("a".into(), Some("2".into())),
        ("b".into(), Some("3".into())),
    );
    assert_eq!(rows(build(&all, "")), [a, b]);
    // From `:a` it is for a project below that, which has other values.
    let mut files = build("", &all);
    files.push(("a/c/build.gradle", String::new()));
    files.push(("a/c/gradle.properties", "va=4\n".into()));
    assert_eq!(rows(files), [("a/c".to_string(), Some("4".into()))]);
}

#[test]
fn a_filter_of_groovy_leaves_a_project_out() {
    let root = format!("configure(subprojects.findAll {{ it.name != 'b' }}) {{ {API_VA} }}");
    let files: Vec<(String, String)> = build(&root, "")
        .into_iter()
        .map(|(p, t)| (p.to_string(), t))
        .collect();
    let out = parse_all(&files, &[]);
    let of = |d: &crate::model::Dependency| out.modules[d.module.0 as usize].path.clone();
    assert_eq!(out.dependencies.iter().map(of).collect::<Vec<_>>(), ["a"]);
}

/// A script that others apply is run for the project that does.
#[test]
fn a_variable_of_an_applied_script_is_worked_out_for_who_applies_it() {
    let x = |root: &str, a: &str, x: &str, path: &str| {
        let mut files = build(root, a);
        files.push(("x.gradle", x.to_string()));
        both(&files, path)
    };
    let apply = "apply from: rootProject.file('x.gradle')";
    // `def w` is no property, and `ext.v` is one of the project.
    let more = "def w = va\next.v = w";
    let used = format!("{apply}\nproject(':a') {{ {API} }}");
    assert_eq!(x(&used, "", more, "build.gradle").as_deref(), Some("1"));
    let own = format!("{apply}\n{API}");
    assert_eq!(x("", &own, more, A).as_deref(), Some("2"));
    assert_eq!(x(apply, API, more, A).as_deref(), Some("1"));
}

#[test]
fn a_kotlin_variable_is_worked_out_once() {
    let use_v = "dependencies { \"api\"(\"org.ex:left:$v\") }";
    let use_va = "dependencies { \"api\"(\"org.ex:left:$va\") }";
    let by = "val va: String by project";
    for (root, want) in [
        (format!("{by}\nproject(\":a\") {{ {use_va} }}"), Some("1")),
        (
            format!("{by}\nval v = va\nproject(\":a\") {{ {use_v} }}"),
            Some("1"),
        ),
        (format!("project(\":a\") {{ {by}\n{use_va} }}"), Some("2")),
        (
            format!("project(\":a\").run {{ {by}\n{use_va} }}"),
            Some("2"),
        ),
        (
            format!("project(\":a\").afterEvaluate {{ {by}\n{use_va} }}"),
            Some("2"),
        ),
    ] {
        let of = row(&kts(&root), "build.gradle.kts", LEFT);
        assert!(of.is_none() || of.as_deref() == want, "{root}: {of:?}");
        if root.starts_with(by) {
            assert_eq!(of.as_deref(), want, "{root}");
        }
    }
    for block in ["subprojects", "allprojects", "configure(subprojects)"] {
        let files = kts(&format!("{by}\n{block} {{ {use_va} }}"));
        let of = row(&files, "a/build.gradle.kts", LEFT);
        assert_eq!(of.as_deref(), Some("1"), "{block}");
    }
    let property = "\"api\"(\"org.ex:left:${property(\"va\")}\")";
    let after = format!("project(\":a\").afterEvaluate {{ dependencies {{ {property} }} }}");
    assert_ne!(
        row(&kts(&after), "build.gradle.kts", LEFT).as_deref(),
        Some("1")
    );
}

/// The version that the root gives all projects is made with its variables.
#[test]
fn the_version_of_all_projects_has_the_value_of_the_root() {
    let root = "def v = va\nallprojects { group = 'g'; version = v }";
    let files: Vec<(String, String)> = build(root, "apply plugin: 'maven-publish'")
        .into_iter()
        .map(|(p, t)| (p.to_string(), t))
        .collect();
    let out = parse_all(&files, &[]);
    let of = out.publications.iter().find(|p| p.coordinate.name == "g:a");
    assert_eq!(of.expect("a publication").version.as_deref(), Some("1"));
}

/// `this` is the script in Groovy and the project of the block in Kotlin.
#[test]
fn this_is_the_script_in_groovy() {
    let used = "dependencies { api \"org.ex:left:${this.va}\" }";
    let of = |s: &str| root(s);
    assert_eq!(
        of(&format!("project(':a') {{ {used} }}")).as_deref(),
        Some("1")
    );
    let v = format!("project(':a').with {{ def v = this.va\n{API} }}");
    assert_eq!(of(&v).as_deref(), Some("1"));
    let v = format!("project(':a').with {{ def v = this.project.va\n{API} }}");
    assert_eq!(of(&v).as_deref(), Some("1"));
    // A script that is run for a project is of that.
    let a = build("", used);
    assert_eq!(both(&a, A).as_deref(), Some("2"));
    let kotlin =
        "project(\":a\") { dependencies { \"api\"(\"org.ex:left:${this.property(\"va\")}\") } }";
    assert_ne!(
        row(&kts(kotlin), "build.gradle.kts", LEFT).as_deref(),
        Some("1")
    );
}

/// What follows a `val` on the next line is no part of it.
#[test]
fn a_statement_after_a_kotlin_declaration_is_one_of_its_own() {
    let used = "dependencies { \"api\"(\"org.ex:left:$version\") }";
    for first in [
        "val vb: String by project",
        "val vb: String? by project",
        "val vb: Map<String, String> by project",
        "lateinit var vb: String",
        "val vb: String",
    ] {
        let mut files = kts(&format!("{first}\nversion = \"8\"\n{used}"));
        files.push(("a/x.txt", String::new()));
        for (p, t) in &mut files {
            if *p == "gradle.properties" {
                t.push_str("version=7\nvb=1\n");
            }
        }
        let of = row(&files, "build.gradle.kts", LEFT);
        assert_eq!(of.as_deref(), Some("8"), "{first}");
    }
}

/// Many blocks, one in another or one after another, take work like their
/// number.
#[test]
fn the_blocks_around_a_variable_take_work_like_their_number() {
    let work = |of: &dyn Fn(usize) -> String| {
        [100, 200, 400].map(|n| {
            let files: Vec<(String, String)> = build(&of(n), "")
                .into_iter()
                .map(|(p, t)| (p.to_string(), t))
                .collect();
            steps_of(|| {
                parse_all(&files, &[]);
            })
        })
    };
    let beside = |n: usize| {
        let of = |i: usize| {
            format!("def v{i} = va\nproject(':a') {{ dependencies {{ api \"x:y{i}:$v{i}\" }} }}\n")
        };
        (0..n).map(of).collect()
    };
    let within = |n: usize| {
        let of = |i: usize| {
            format!("project(':a') {{ def v{i} = va\n dependencies {{ api \"x:y{i}:$v{i}\" }} }}\n")
        };
        let all: String = (0..n).map(of).collect();
        format!("project(':b') {{\n{all}}}")
    };
    for of in [&beside as &dyn Fn(usize) -> String, &within] {
        let w = work(of);
        assert!(w.windows(2).all(|w| w[1] <= 3 * w[0]), "{w:?}");
    }
}

/// `configure(rootProject)` and `configure(project(":a"))` name one project, as
/// `project(":a") { ... }` does. Measured with Gradle 7.6, 8.14 and 9.2.
#[test]
fn a_block_that_configures_one_project_has_its_values() {
    let of = |script: &str| root(&format!("ext.va = '3'\n{script} {{ {USES} }}"));
    for (script, want) in [
        ("configure(rootProject)", Some("3")),
        ("configure(project(':'))", Some("3")),
        ("rootProject.configure(rootProject)", Some("3")),
        ("project(':a')", Some("2")),
        ("configure(project(':a'))", Some("2")),
        // Each has its own; the first row is that of the root.
        ("configure([rootProject, project(':a')])", Some("3")),
        // Which ones these are is not read.
        ("configure(findAll())", None),
        ("configure(project(\":${x}\"))", None),
    ] {
        assert_eq!(of(script).as_deref(), want, "{script}");
    }
    // The root is that of the build, whatever block names it.
    for (around, want) in [
        ("project(':b')", Some("3")),
        ("subprojects", Some("3")),
        ("configure([project(':a')])", Some("3")),
    ] {
        for own in [USES, "def v = va\ndependencies { api \"org.ex:left:$v\" }"] {
            let script = format!("ext.va = '3'\n{around} {{ configure(rootProject) {{ {own} }} }}");
            assert_eq!(root(&script).as_deref(), want, "{script}");
        }
    }
    // What one gives the root is not followed, and never taken for the value of
    // the property file.
    let gives = |of: &str| root(&format!("configure({of}) {{ ext.va = '4' }}\n{API_VA}"));
    assert_eq!(gives("rootProject"), None);
    assert_eq!(gives("project(':a')").as_deref(), Some("1"));
    let files =
        kts("configure(listOf(rootProject)) { dependencies { \"api\"(\"org.ex:left:$va\") } }\n");
    assert_eq!(both(&files, "build.gradle.kts"), None);
}
