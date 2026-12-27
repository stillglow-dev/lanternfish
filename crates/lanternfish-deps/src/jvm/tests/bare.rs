//! What only projects without a script use, and what is no use. What is wanted is
//! what Gradle 7.6, 8.14 and 9.2 say of the same build: a row of a project without a
//! script is in the module of the script that has the block.

use super::blocks::{D, build, read, rows};
use super::*;

/// The rows of a build in which only the projects `with` have a script.
fn of(more: &str, root: &str, with: &[&str]) -> String {
    let mut files = build(false, more, &root.replace('D', D), "");
    files.retain(|(p, _)| {
        let own = p.strip_suffix("/build.gradle");
        own.is_none_or(|at| with.contains(&at))
    });
    rows(&read(&files))
}

fn check(cases: &[(&str, &[&str], &str)]) {
    let mut wrong = Vec::new();
    for (root, with, want) in cases {
        let got = of("", root, with);
        if got != *want {
            wrong.push(format!("{root} with {with:?}: {got}, not {want}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn what_only_a_project_without_a_script_uses_has_a_row() {
    check(&[
        (
            "configure(subprojects.findAll { it.name == 'a' }) { D }",
            &["b"],
            ".",
        ),
        ("subprojects { if (name == 'a') { D } }", &["b"], "."),
        ("subprojects { if (name == 'a') D }", &["b"], "."),
        ("subprojects { if (name in ['a', 'c']) { D } }", &["b"], "."),
        (
            "subprojects { p -> if (p.name == 'a') { p.D } }",
            &["b"],
            ".",
        ),
        (
            "subprojects.each { p -> if (p.name == 'a') { p.D } }",
            &["b"],
            ".",
        ),
        ("project(':a') { subprojects { D } }", &["b"], "."),
        ("subprojects { D }", &[], "."),
        // One with a script has it, and those without one too.
        ("subprojects { if (name != 'a') { D } }", &["b"], ".? b"),
        ("subprojects { D }", &["b"], ". b"),
        ("subprojects { if (name == 'a') { D } }", &["a"], "a"),
        // It has it when the condition holds, and that is not known.
        ("configure(subprojects.findAll { q }) { D }", &[], ".?"),
        ("subprojects { if (name == 'a' && q) { D } }", &["b"], ".?"),
        ("subprojects { if (name == 'z') { D } }", &["b"], ".?"),
        ("allprojects { if (name == 'r') { D } }", &["b"], "."),
    ]);
}

/// A version of its own is that of the project without a script.
#[test]
fn such_a_row_has_the_value_of_its_project() {
    let uses = "dependencies { implementation \"g:v:${project.version}\" }";
    let one = format!(
        "project(':a').version = '2'\nproject(':b').version = '3'\nsubprojects {{ if (name == 'a') {{ {uses} }} }}"
    );
    assert_eq!(of("", &one, &["b"]), ".=2");
    // Of two it is not said which one.
    let two = one.replace("name == 'a'", "name in ['a', 'c']");
    assert_eq!(of("", &two, &["b"]), ".~");
}

/// Which projects there are has to be known for a row that is certain.
#[test]
fn a_project_that_the_settings_may_have_can_use_it() {
    let root = "subprojects { if (name == 'z') { D } }";
    assert_eq!(of("", root, &["b"]), ".?");
    assert_eq!(of("include(q())", root, &["b"]), ".?");
}

/// A script that is applied to such a project alone.
#[test]
fn a_script_applied_to_a_project_without_one_has_its_rows() {
    let with = |root: &str, script: &str| {
        let mut files = build(false, "", root, "");
        files.retain(|(p, _)| !p.starts_with("a/"));
        files.push(("x.gradle".into(), format!("{script}\n")));
        rows(&read(&files))
    };
    let apply = "apply from: rootProject.file('x.gradle')";
    let one = format!("subprojects {{ if (name == 'a') {{ {apply} }} }}");
    assert_eq!(with(&one, D), ".");
    assert_eq!(with(&one, &format!("if (name == 'a') {{ {D} }}")), ".");
    assert_eq!(with(&one, &format!("if (name == 'b') {{ {D} }}")), "");
    assert_eq!(with(&one, &format!("if (q) {{ {D} }}")), ".?");
    let open = one.replace("name == 'a'", "name == 'a' && q");
    assert_eq!(with(&open, D), ".?");
    // The one with a script has a note instead: what it applies is not read there.
    let all = format!("subprojects {{ {apply} }}");
    assert_eq!(with(&all, D), ".");
}

/// The same for a convention script with a block for such a project.
#[test]
fn a_convention_script_has_a_row_for_a_project_without_one() {
    let with = |root: &str| {
        let mut files = build(false, "", root, "");
        files.retain(|(p, _)| !p.starts_with("a/"));
        let conv = "subprojects { if (name == 'a') { D } }\n".replace('D', D);
        files.push(("buildSrc/src/main/groovy/conv.gradle".into(), conv));
        rows(&read(&files))
    };
    assert_eq!(with("apply plugin: 'conv'"), ".");
    assert_eq!(with("if (q) { apply plugin: 'conv' }"), ".?");
}

/// The Spring plugin gives a package a version where something uses it.
#[test]
fn a_managed_version_is_no_use() {
    let managed = "dependencyManagement { dependencies { dependency 'g:v:1' } }";
    let all = ["a", "a/c", "b"];
    for root in [
        managed.to_string(),
        format!("subprojects {{ {managed} }}"),
        format!("def libs = subprojects\nconfigure(libs) {{ {managed} }}"),
        "dependencyManagement { dependencies { dependency(group: 'g', name: 'v', version: '1') } }"
            .into(),
        "dependencyManagement { dependencies { dependency('g:v:1') { exclude 'g:w' } } }".into(),
        "dependencyManagement { dependencies { dependencySet(group: 'g', version: '1') { entry 'v' } } }"
            .into(),
        "dependencyManagement { testImplementation { dependencies { dependency 'g:v:1' } } }".into(),
    ] {
        let files = build(false, "", &root, "");
        let out = read(&files);
        assert_eq!(rows(&out), "", "{root}");
        assert_eq!(out.dependencies.len(), 0, "{root}");
        // It is read, so nothing is said to be missing.
        let start = crate::model::not_in_full::PREFIX;
        assert!(!has_diag(&out, DiagCode::UnevaluatedExpression, start), "{root}");
    }
    // Behind it, a use is one.
    let both = format!("subprojects {{ {managed}\n{D} }}");
    assert_eq!(of("", &both, &all), "a a/c b");
    let import = "dependencyManagement { imports { mavenBom 'g:v:1' } }";
    assert_eq!(of("", import, &all), ".");
}

/// One whose version is that of each project is another one for each.
#[test]
fn a_row_with_the_version_of_each_project_is_not_that_of_another_one() {
    let of = |version: &str| {
        let d = format!("dependencies {{ implementation \"g:v:{version}\" }}");
        let one = "version = '1'\nproject(':b') { version = '2' }\n";
        let root = format!("subprojects {{ version = '3' }}\n{one}subprojects {{ {d} }}\n");
        let files = [
            ("settings.gradle", "include 'a', 'b'\n"),
            ("build.gradle", &root),
            ("b/build.gradle", ""),
        ];
        let files: Vec<_> = files
            .iter()
            .map(|(p, t)| (p.to_string(), t.to_string()))
            .collect();
        rows(&read(&files))
    };
    assert_eq!(of("${project.version}"), ".=3 b=2");
    assert_eq!(of("${rootProject.version}"), ". b");
    assert_eq!(of("9"), ".=9 b=9");
}
