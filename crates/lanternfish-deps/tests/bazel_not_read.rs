//! No parser reads Bazel files, so nothing may tell a caller that the
//! graph covers Bazel. A parser that starts to must change those texts.

use lanternfish_deps::{Ecosystem, default_parsers};

#[test]
fn no_parser_reads_bazel_files() {
    let paths = [
        "MODULE.bazel",
        "MODULE.bazel.lock",
        "WORKSPACE",
        "WORKSPACE.bazel",
        "BUILD",
        "BUILD.bazel",
        "lib/BUILD.bazel",
        "deps.bzl",
        "maven_install.json",
    ];
    for p in default_parsers() {
        assert!(!p.ecosystems().contains(&Ecosystem::Bazel), "{p:?}");
        let asked = p.detect(&paths);
        assert!(asked.is_empty(), "{p:?} reads {asked:?}");
    }
}
