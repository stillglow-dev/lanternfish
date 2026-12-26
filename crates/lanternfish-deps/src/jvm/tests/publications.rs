//! The publications that Gradle scripts declare: whose they are and what they are
//! called. What is wanted is what Gradle 8.14 has of the same build.

use super::blocks::{build, read};
use super::*;

const M: &str = "apply plugin: 'maven-publish'\n";

/// The publications by name, with the folder of the module: with `?` when it is
/// not known whether it is one. Then the names that are noted as not known.
pub(super) fn of(files: &[(String, String)]) -> String {
    let out = read(files);
    let open = |m: &Module| {
        let mut all = out.diagnostics.iter();
        all.any(|d| {
            d.provenance.path == m.manifest_path
                && d.message.starts_with(crate::model::publish_unknown::PREFIX)
        })
    };
    let mut all: Vec<String> = out
        .publications
        .iter()
        .map(|p| {
            let m = &out.modules[p.module.0 as usize];
            let at = if m.path.is_empty() { "." } else { &m.path };
            let version = p.version.as_deref().filter(|v| *v != "1");
            let version = version.map_or_else(String::new, |v| format!("@{v}"));
            let open = if open(m) { "?" } else { "" };
            format!("{at}={}{version}{open}", p.coordinate.name)
        })
        .collect();
    all.sort();
    let noted = out
        .diagnostics
        .iter()
        .filter_map(|d| d.message.strip_prefix(crate::model::computed_name::PREFIX));
    let mut noted: Vec<String> = noted.map(|n| format!("~{n}")).collect();
    noted.sort();
    all.extend(noted);
    all.join(" ")
}

fn groovy(root: &str, a: &str) -> String {
    let root = format!("allprojects {{ group = 'g'\n version = '1' }}\n{root}");
    of(&build(
        false,
        "",
        &root.replace("M;", M),
        &a.replace("M;", M),
    ))
}

pub(super) fn check(cases: &[(&str, &str, &str)]) {
    let mut wrong = Vec::new();
    for (root, a, want) in cases {
        let of = groovy(root, a);
        if of != *want {
            wrong.push(format!("{root} / {a}: {of}, not {want}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A root project with projects below it that publishes itself.
#[test]
fn a_root_project_that_publishes_itself_is_found_or_noted() {
    check(&[
        (
            "M;publishing { publications { m(MavenPublication) { } } }",
            "",
            ".=g:r",
        ),
        (
            "M;publishing { publications { m(MavenPublication) { artifactId = 'x' } } }",
            "",
            ".=g:x",
        ),
        (
            "M;publishing { publications { m(MavenPublication) { groupId = 'h'\n version = '2' } } }",
            "",
            ".=h:r@2",
        ),
        (
            "M;publishing { publications { m(MavenPublication) { artifactId = q } } }",
            "",
            "~g:*",
        ),
        // It has no publication, as far as this is read.
        ("M;", "", "~g:r"),
        ("M;publishing { }", "", "~g:r"),
        (
            "if (x) { M;publishing { publications { m(MavenPublication) } } }",
            "",
            "~g:r",
        ),
        (
            "if (name == 'x') { M;publishing { publications { m(MavenPublication) } } }",
            "",
            "",
        ),
        // Nothing says that it does.
        ("", "", "a/c=g:c a=g:a b=g:b"),
        (
            "",
            "M;publishing { publications { m(MavenPublication) } }",
            "a=g:a",
        ),
        (
            "subprojects { M;publishing { publications { m(MavenPublication) } } }",
            "",
            "a/c=g:c a=g:a b=g:b",
        ),
        (
            "allprojects { M;publishing { publications { m(MavenPublication) } } }",
            "",
            ".=g:r a/c=g:c a=g:a b=g:b",
        ),
    ]);
}

/// A block for several projects gives each a publication of its own name.
#[test]
fn a_shared_block_names_the_publication_of_each_project() {
    let one = |body: &str| {
        format!(
            "subprojects {{ M;publishing {{ publications {{ m(MavenPublication) {{ {body} }} }} }} }}"
        )
    };
    for (body, want) in [
        (
            "artifactId = \"x-${project.name}\"",
            "a/c=g:x-c a=g:x-a b=g:x-b",
        ),
        ("artifactId = project.name", "a/c=g:c a=g:a b=g:b"),
        ("artifactId project.name", "a/c=g:c a=g:a b=g:b"),
        ("artifactId = 'x'", "a/c=g:x a=g:x b=g:x"),
        ("setArtifactId('x')", "a/c=g:x a=g:x b=g:x"),
        ("it.artifactId = 'x'", "a/c=g:x a=g:x b=g:x"),
        ("groupId = 'h'", "a/c=h:c a=h:a b=h:b"),
        (
            "artifactId = \"${rootProject.name}-${project.name}\"",
            "a/c=g:r-c a=g:r-a b=g:r-b",
        ),
        (
            "artifactId = \"${rootProject.name.toLowerCase()}-x\"",
            "a/c=g:r-x a=g:r-x b=g:r-x",
        ),
        // The name of the publication, one that is not known, and a branch.
        ("artifactId = \"x-$name\"", "a/c=g:x-m a=g:x-m b=g:x-m"),
        ("artifactId = name", "a/c=g:m a=g:m b=g:m"),
        (
            "artifactId = \"x-$y\"",
            "a/c=g:c a=g:a b=g:b ~g:* ~g:* ~g:*",
        ),
        (
            "artifactId = rootProject.name + '-x'",
            "a/c=g:c a=g:a b=g:b ~g:* ~g:* ~g:*",
        ),
        (
            "if (x) { artifactId = 'x' }",
            "a/c=g:c a=g:a b=g:b ~g:* ~g:* ~g:*",
        ),
        (
            "if (x) artifactId = 'x'",
            "a/c=g:c a=g:a b=g:b ~g:* ~g:* ~g:*",
        ),
        ("groupId = y", "~*:* ~*:* ~*:*"),
        // In the block of its POM, and in one in that.
        ("pom { artifactId = 'x' }", "a/c=g:x a=g:x b=g:x"),
        ("pom { groupId = 'h'\n name = 'x' }", "a/c=h:c a=h:a b=h:b"),
        // What follows such a block, or a branch, is not in it.
        ("y { z = 1 }\n artifactId = 'x'", "a/c=g:x a=g:x b=g:x"),
        ("if (y) { z = 1 }\n artifactId = 'x'", "a/c=g:x a=g:x b=g:x"),
        (
            "pom { y { artifactId = 'x' } }",
            "a/c=g:c a=g:a b=g:b ~g:* ~g:* ~g:*",
        ),
        ("pom { version = '2' }", "a/c=g:c@2 a=g:a@2 b=g:b@2"),
        ("pom { name = 'x' }", "a/c=g:c a=g:a b=g:b"),
        ("println(artifactId)", "a/c=g:c a=g:a b=g:b"),
    ] {
        assert_eq!(groovy(&one(body), ""), want, "{body}");
    }
    check(&[
        // Each form that makes one.
        (
            "project(':a') { M;publishing { publications { create('m', MavenPublication) { artifactId = 'x' } } } }",
            "",
            "a=g:x",
        ),
        (
            "project(':a') { M;publishing.publications { register('m', MavenPublication) { artifactId = 'x' } } }",
            "",
            "a=g:x",
        ),
        (
            "project(':a') { M;publishing.publications.create('m', MavenPublication) { artifactId = 'x' } }",
            "",
            "a=g:x",
        ),
        // Two of one project, and the same one again.
        (
            "",
            "M;publishing { publications { m(MavenPublication) { artifactId = 'x' }\n n(MavenPublication) { } } }",
            "a=g:a a=g:x",
        ),
        (
            "",
            "M;publishing { publications { m(MavenPublication) { artifactId = 'x' }\n m(MavenPublication) { artifactId = 'y' } } }",
            "a=g:y",
        ),
        (
            "project(':a') { M;publishing { publications { m(MavenPublication) { artifactId = 'x' } } } }",
            "publishing { publications { m(MavenPublication) { groupId = 'h' } } }",
            "a=h:x",
        ),
        (
            "",
            "M;publishing { publications { m(MavenPublication) { artifactId = 'x' }\n if (y) { m(MavenPublication) { artifactId = 'z' } } } }",
            "a=g:z ~g:*",
        ),
        // What the script of the project says comes last.
        (
            "project(':a') { M;publishing { publications { m(MavenPublication) { artifactId = 'x' } } } }",
            "publishing { publications { m(MavenPublication) { artifactId = 'y' } } }",
            "a=g:y",
        ),
        // For projects that are not known: each may be one.
        (
            "configure(q) { M;publishing { publications { m(MavenPublication) { artifactId = project.name } } } }",
            "",
            "a/c=g:c? a=g:a? b=g:b? ~*:*",
        ),
        // One that is given a name in another place.
        (
            "",
            "M;publishing { publications { m(MavenPublication)\n withType(MavenPublication) { artifactId = 'x' } } }",
            "a=g:x",
        ),
        (
            "",
            "M;publishing { publications { m(MavenPublication)\n withType(MavenPublication) { pom { } } } }",
            "a=g:a",
        ),
        // A condition on the project.
        (
            "subprojects { M;if (name != 'b') { publishing { publications { m(MavenPublication) } } } }",
            "",
            "a/c=g:c a=g:a",
        ),
        (
            "subprojects { M;if (x) { publishing { publications { m(MavenPublication) } } } }",
            "",
            "a/c=g:c? a=g:a? b=g:b?",
        ),
        // Beside one that is certain the other one is noted.
        (
            "",
            "M;publishing { publications { m(MavenPublication) } }\nif (x) { publishing { publications { n(MavenPublication) { artifactId = 'n' } } } }",
            "a=g:a ~g:n",
        ),
        // The plugin alone publishes nothing where others declare what they do.
        (
            "subprojects { M; }",
            "publishing { publications { m(MavenPublication) } }",
            "a=g:a",
        ),
        // Unless something there is not read.
        (
            "subprojects { M; }",
            "publishing { publications { m(MavenPublication) } }\nproject(':b') { dependencies { more() } }",
            "a=g:a b=g:b?",
        ),
        (
            "subprojects { M; }\napply plugin: 'y.z'",
            "publishing { publications { m(MavenPublication) } }",
            "a/c=g:c? a=g:a b=g:b?",
        ),
        // A name of the archives.
        (
            "subprojects { M;base { archivesName = \"x-$name\" }\n publishing { publications { m(MavenPublication) { artifactId = base.archivesName.get() } } } }",
            "",
            "a/c=g:x-c a=g:x-a b=g:x-b",
        ),
        (
            "subprojects { M;if (x) { archivesBaseName = 'x' }\n publishing { publications { m(MavenPublication) { artifactId = archivesBaseName } } } }",
            "",
            "a/c=g:c a=g:a b=g:b ~g:* ~g:* ~g:*",
        ),
        (
            "subprojects { M;if (x) { base { archivesName = 'x' } }\n publishing { publications { m(MavenPublication) { artifactId = base.archivesName.get() } } } }",
            "",
            "a/c=g:x a=g:x b=g:x ~g:* ~g:* ~g:*",
        ),
        (
            "subprojects { M;publishing { publications { m(MavenPublication) { artifactId = archivesBaseName } } } }",
            "",
            "a/c=g:c a=g:a b=g:b ~g:* ~g:* ~g:*",
        ),
    ]);
}

/// A project that has no script here: its publication is one of the module of
/// the script that declares it.
#[test]
fn a_project_without_a_script_publishes_by_the_script_that_declares_it() {
    let of = |settings: &str, root: &str| {
        let root = format!("allprojects {{ group = 'g'\n version = '1' }}\n{root}");
        of(&build(false, settings, &root.replace("M;", M), ""))
    };
    const D: &str = "include 'd'";
    let block = |over: &str, body: &str| {
        format!(
            "{over} {{ M;publishing {{ publications {{ m(MavenPublication) {{ {body} }} }} }} }}"
        )
    };
    for (settings, root, want) in [
        (D, block("project(':d')", ""), ".=g:d"),
        (D, block("project(':d')", "artifactId = 'x'"), ".=g:x"),
        (
            D,
            block("subprojects", "artifactId = \"x-${project.name}\""),
            ".=g:x-d a/c=g:x-c a=g:x-a b=g:x-b",
        ),
        (
            D,
            block("configure(subprojects.findAll { it.name != 'd' })", ""),
            "a/c=g:c a=g:a b=g:b",
        ),
        (
            D,
            block("configure(subprojects.findAll { q })", ""),
            "a/c=g:c? a=g:a? b=g:b? ~g:d",
        ),
        (
            "include 'd'\nproject(':d').name = 'e'",
            block("project(':e')", ""),
            ".=g:e",
        ),
        // Its folder says nothing of the name.
        (
            "include 'd'\nif (x) { project(':d').projectDir = file('e') }",
            block("project(':d')", ""),
            ".=g:d",
        ),
        // One whose name can be another one.
        (
            "include 'd'\nrootProject.children.each { it.name = x }",
            block("subprojects", ""),
            "a/c=g:c a=g:a b=g:b ~g:* ~g:* ~g:* ~g:*",
        ),
        (
            "rootProject.children.each { it.name = x }",
            block("subprojects", "artifactId = \"x-${project.name}\""),
            "a/c=g:c a=g:a b=g:b ~g:* ~g:* ~g:*",
        ),
        // One that need not be there.
        ("if (x) { include 'd' }", block("project(':d')", ""), ""),
        (D, block("project(':a')", ""), "a=g:a"),
    ] {
        assert_eq!(of(settings, &root), want, "{settings} {root}");
    }
    // No project below the root has a script.
    let mut files = build(false, D, &block("subprojects", "").replace("M;", M), "");
    files.retain(|(p, _)| !p.contains('/'));
    files[1]
        .1
        .insert_str(0, "allprojects { group = 'g'\n version = '1' }\n");
    assert_eq!(super::publications::of(&files), ".=g:a .=g:b .=g:c .=g:d");
    files[1].1.push_str("\napply plugin: 'y.z'\n");
    assert_eq!(super::publications::of(&files), ".=g:a .=g:b .=g:c .=g:d");
}

#[test]
fn a_kotlin_script_declares_a_publication_in_the_same_way() {
    let of = |root: &str| {
        let plugin = "apply(plugin = \"maven-publish\")\n";
        let root = format!("allprojects {{ group = \"g\"; version = \"1\" }}\n{root}");
        of(&build(true, "", &root.replace("M;", plugin), ""))
    };
    for (make, want) in [
        (
            "create<MavenPublication>(\"m\") { artifactId = \"x\" }",
            "a=g:x",
        ),
        (
            "register<MavenPublication>(\"m\") { artifactId = \"x-${project.name}\" }",
            "a=g:x-a",
        ),
        (
            "create(\"m\", MavenPublication::class) { artifactId = \"x\" }",
            "a=g:x",
        ),
        (
            "val m by creating(MavenPublication::class) { artifactId = \"x\" }",
            "a=g:x",
        ),
        ("create<MavenPublication>(\"m\")", "a=g:a"),
        (
            "create<MavenPublication>(\"m\") { artifactId = \"$name-x\" }",
            "a=g:m-x",
        ),
        (
            "create<MavenPublication>(\"m\") { artifactId = \"${rootProject.name.lowercase()}-x\" }",
            "a=g:r-x",
        ),
        (
            "create<MavenPublication>(\"m\"); withType<MavenPublication>().configureEach { artifactId = \"x\" }",
            "a=g:x",
        ),
    ] {
        let root = format!(
            "project(\":a\") {{ M;configure<PublishingExtension> {{ publications {{ {make} }} }} }}"
        );
        assert_eq!(of(&root), want, "{make}");
    }
}

/// More publications than are read, and more projects without a script.
#[test]
fn the_publications_of_a_script_have_a_bound() {
    let run = |n: usize| {
        let all: String = (0..n)
            .map(|i| format!("p{i}(MavenPublication) {{ artifactId = 'x{i}' }}\n"))
            .collect();
        let text = groovy("", &format!("M;publishing {{ publications {{ {all} }} }}"));
        text.split(' ').filter(|p| !p.starts_with('~')).count()
    };
    assert_eq!([run(3), run(64), run(65)], [3, 64, 1]);
}

/// Why a project publishes nothing: a block for another one is no reason, and a
/// filter that takes it out is one.
#[test]
fn a_block_for_another_project_is_no_reason() {
    let why = |root: &str| {
        let root = format!("allprojects {{ group = 'g' }}\n{root}").replace("M;", M);
        let out = read(&build(false, "", &root, ""));
        let mut all = out.diagnostics.iter().map(|d| d.message.clone());
        all.find(|m| m.starts_with("project :a") && m.contains("; no publication"))
    };
    let other = why("project(':b') { M; }").expect("a note");
    assert!(other.contains("applies no publishing plugin"), "{other}");
    let two = why("project(':b') { M; }\nproject(':a:c') { M; }").expect("a note");
    assert_eq!(two, other);
    let filter = "configure(subprojects.findAll { it.name != 'a' }) { M; }";
    let filter = why(filter).expect("a note");
    assert!(filter.contains("excluded by name"), "{filter}");
}

/// The script of a build in which no other project has one stands for these.
#[test]
fn a_plugin_that_reaches_no_project_with_a_script_counts_for_the_script() {
    let of = |root: &str, other: bool| {
        let mut files = build(false, "", &root.replace("M;", M), "");
        files.retain(|(p, _)| !p.contains('/') || other && p.starts_with("b/"));
        files[1]
            .1
            .insert_str(0, "allprojects { group = 'g'\n version = '1' }\n");
        super::publications::of(&files)
    };
    let all = "subprojects { M; }";
    assert_eq!(of(all, false), ".=g:r?");
    assert_eq!(of(all, true), "b=g:b? ~g:a ~g:c");
    // None of those with a script is one that the block is for, and the one that
    // it is for has no publication, as far as this is read.
    assert_eq!(of("project(':a') { M; }", true), "~g:a");
}

/// A convention script runs before the rest of the script that applies it, and
/// one that need not be applied publishes nothing for certain.
#[test]
fn a_convention_script_declares_for_its_projects() {
    let of_a = |a: &str, artifact: &str| {
        let root = "allprojects { group = 'g'\n version = '1' }";
        let mut files = build(false, "", root, &a.replace("M;", M));
        let c =
            format!("{M}publishing {{ publications {{ m(MavenPublication) {{ {artifact} }} }} }}");
        files.push(("buildSrc/src/main/groovy/c.gradle".into(), c));
        of(&files)
    };
    let own = "publishing { publications { m(MavenPublication) { artifactId = 'y' } } }";
    assert_eq!(of_a("apply plugin: 'c'", ""), "a=g:a");
    assert_eq!(of_a("apply plugin: 'c'", "artifactId = 'x'"), "a=g:x");
    let both = format!("apply plugin: 'c'\n{own}");
    assert_eq!(of_a(&both, "artifactId = 'x'"), "a=g:y");
    assert_eq!(of_a("if (x) { apply plugin: 'c' }", ""), "a=g:a?");
}
