//! Scripts whose brackets have no other one: they are read as far as they can be.

use std::sync::mpsc;
use std::time::Duration;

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

/// Read each of `texts` on a thread of its own, and say which one does not end.
fn read_in_time(texts: Vec<String>) {
    let (done, next) = mpsc::channel();
    let all = texts.clone();
    std::thread::spawn(move || {
        for text in &all {
            read(text);
            if done.send(()).is_err() {
                return;
            }
        }
    });
    for text in texts {
        // Also when the thread has ended with a panic there is nothing more to get.
        let read = next.recv_timeout(Duration::from_secs(20));
        assert!(read.is_ok(), "{text:?} is not read: {read:?}");
    }
}

#[test]
fn a_chain_with_an_open_bracket_ends() {
    let texts = [
        "publications{e(MavenPublication).c(",
        "publications{e(MavenPublication).c(a)",
        "publications{e(MavenPublication).findAll{",
        "publications{e(MavenPublication).matching(a).all(",
        "publications{withType(MavenPublication).configureEach(a, {",
        "publications{a.b{version='1'}.c(",
    ];
    read_in_time(texts.map(String::from).to_vec());
}

/// Short texts of words and brackets in any order are read.
#[test]
fn any_order_of_brackets_and_words_is_read() {
    const PARTS: &[&str] = &[
        "{",
        "}",
        "(",
        ")",
        "[",
        "]",
        ".",
        ",",
        "'",
        "\"",
        "publications",
        "MavenPublication",
        "configure",
        "dependencies",
        "a",
        "e",
        "c",
    ];
    let mut seed = 0x5eed_u64;
    let mut any = |below: usize| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        // The upper bits have the longer period.
        (seed >> 33) as usize % below
    };
    let mut texts = Vec::new();
    for n in 0..4500 {
        // Two in three start where publications are read.
        const STARTS: &[&str] = &["", "publications{", "publications{e(MavenPublication)."];
        let mut text = STARTS[n % STARTS.len()].to_string();
        for _ in 0..=any(14) {
            text.push_str(PARTS[any(PARTS.len())]);
            // Words next to each other are one.
            text.push_str(["", " "][any(2)]);
        }
        texts.push(text);
    }
    read_in_time(texts);
}
