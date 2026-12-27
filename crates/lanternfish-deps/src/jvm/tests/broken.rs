//! Scripts whose brackets have no other one: they are read as far as they can be.

use super::{pubs, run};

/// Read `text` as each kind of script.
fn read(text: &str) {
    for path in ["build.gradle", "build.gradle.kts"] {
        run(&[(path, text)]);
    }
}

/// Those of `texts` that cannot be read.
fn unreadable<'t>(texts: &[&'t str]) -> Vec<&'t str> {
    let all = texts.iter().copied();
    all.filter(|text| std::panic::catch_unwind(|| read(text)).is_err())
        .collect()
}

#[test]
fn a_bracket_without_its_other_one_is_no_place() {
    let texts = [
        // What a block is called on.
        "}[].a{",
        ").a{",
        "a)[].configure{",
        "].each{",
        // The function that a block is one of.
        "'').configure(){",
        "a.b).each{ version = '1' }",
        "a).each{ version = '1' }",
        ").with{ group = 'g' }",
        // What publications are of.
        "a).publications{ b(MavenPublication) { version = '1' } }",
        "').extensions.publications.all{ version = '1' }",
        "x).extensions.publishing.publications{ b(MavenPublication) }",
        // A publication whose call has no end.
        "publications{ e(MavenPublication",
        "publications{ create<MavenPublication>(",
        "publications{ create('a', MavenPublication { version = '1' }",
        "publications{ withType(MavenPublication].all { version = '1' }",
    ];
    assert_eq!(unreadable(&texts), [""; 0]);
}

/// The first block of the script is not that of a call which has no end.
#[test]
fn a_call_without_its_end_takes_nothing_from_the_start() {
    let text = "{ artifactId = \"z\" }\ngroup = \"g\"\npublications { create<MavenPublication>(";
    let out = run(&[("a/build.gradle.kts", text)]);
    let names: Vec<_> = pubs(&out).into_iter().map(|p| p.0).collect();
    assert_eq!(names, ["g:a"]);
}
