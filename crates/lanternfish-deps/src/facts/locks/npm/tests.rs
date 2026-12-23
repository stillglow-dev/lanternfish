//! Tests of the npm reader: one per rule, then hostile files.

use super::super::tests::{edge_lines, entry_lines, reasons};
use super::super::{EntrySource, LockState, flag};
use super::*;

const V1: &str = include_str!("../fixtures/npm-v1.json");
const V2: &str = include_str!("../fixtures/npm-v2.json");
const V3: &str = include_str!("../fixtures/npm-v3.json");

fn read_text(text: &str) -> LockGraph {
    read(text.as_bytes(), &Limits::DEFAULT, &LockCaps::DEFAULT)
}

fn read_with(text: &str, caps: LockCaps) -> (LockGraph, usize) {
    read_counted(text.as_bytes(), &Limits::DEFAULT, &caps)
}

/// A version 3 file with these members of `packages`, one per line, the
/// first on line 2.
fn v3(packages: &[&str]) -> String {
    format!(
        "{{\"lockfileVersion\":3,\"packages\":{{\n{}\n}}}}",
        packages.join(",\n")
    )
}

/// A version 1 file with these members of `dependencies`, as [`v3`].
fn v1(dependencies: &[&str]) -> String {
    format!(
        "{{\"lockfileVersion\":1,\"requires\":true,\"dependencies\":{{\n{}\n}}}}",
        dependencies.join(",\n")
    )
}

const READ: (Option<LockReason>, Option<LockReason>) = (None, None);

fn both(why: LockReason) -> (Option<LockReason>, Option<LockReason>) {
    (Some(why), Some(why))
}

fn edges_only(why: LockReason) -> (Option<LockReason>, Option<LockReason>) {
    (None, Some(why))
}

// ------------------------------------------------------ versions 2 and 3

#[test]
fn one_version_installed_twice_is_two_entries_with_their_own_children() {
    let g = read_text(V3);
    assert_eq!(reasons(&g), READ);
    assert_eq!(
        entry_lines(&g),
        [
            "shop@1.0.0:7",
            "leaf@1.0.0:18",
            "left@1.2.0:23",
            "leaf@3.0.0:28",
            "twin@2.0.0:32",
            "lint@5.0.0:37",
            "right@1.1.0:42",
            "twin@2.0.0:47",
            "@0.1.0:52",
        ]
    );
    // The twin on line 32 needs leaf 3 and the one on line 47 needs leaf 1.
    // Merged, `left` would seem to bring in leaf 1.
    assert_eq!(
        edge_lines(&g),
        [
            "shop@1.0.0:7 > left@1.2.0:23 Normal",
            "shop@1.0.0:7 > lint@5.0.0:37 Dev",
            "shop@1.0.0:7 > right@1.1.0:42 Normal",
            "shop@1.0.0:7 > @0.1.0:52 Normal",
            "left@1.2.0:23 > twin@2.0.0:32 Normal",
            "twin@2.0.0:32 > leaf@3.0.0:28 Normal",
            "right@1.1.0:42 > twin@2.0.0:47 Normal",
            "twin@2.0.0:47 > leaf@1.0.0:18 Normal",
            "@0.1.0:52 > leaf@1.0.0:18 Normal",
        ]
    );
    assert_eq!(g.format_version.as_deref(), Some("3"));
    assert_eq!((g.skipped, g.dangling), (0, 0));
}

#[test]
fn version_2_ignores_the_old_part() {
    let g = read_text(V2);
    assert_eq!(reasons(&g), READ);
    assert_eq!(entry_lines(&g), ["shop@1.0.0:7", "left@1.2.0:12"]);
    assert_eq!(edge_lines(&g), ["shop@1.0.0:7 > left@1.2.0:12 Normal"]);
    assert_eq!(g.format_version.as_deref(), Some("2"));
}

#[test]
fn entries_are_in_file_order_not_in_key_order() {
    let g = read_text(&v3(&[
        r#""node_modules/z":{"version":"1.0.0"}"#,
        r#""":{}"#,
        r#""node_modules/a":{"version":"1.0.0"}"#,
    ]));
    assert_eq!(entry_lines(&g), ["z@1.0.0:2", "@:3", "a@1.0.0:4"]);
}

#[test]
fn a_walk_tries_each_folder_above_and_the_nearest_wins() {
    let g = read_text(&v3(&[
        r#""":{}"#,
        r#""apps/web":{"name":"web","dependencies":{"x":"*","y":"*","z":"*"}}"#,
        r#""apps/web/node_modules/x":{"version":"1.0.0"}"#,
        r#""apps/node_modules/x":{"version":"2.0.0"}"#,
        r#""apps/node_modules/y":{"version":"2.0.0"}"#,
        r#""node_modules/x":{"version":"3.0.0"}"#,
        r#""node_modules/y":{"version":"3.0.0"}"#,
        r#""node_modules/z":{"version":"3.0.0"}"#,
    ]));
    assert_eq!(
        edge_lines(&g),
        [
            "web@:3 > x@1.0.0:4 Normal",
            "web@:3 > y@2.0.0:6 Normal",
            "web@:3 > z@3.0.0:9 Normal",
        ]
    );
    assert_eq!(reasons(&g), READ);
}

#[test]
fn a_folder_without_an_entry_does_not_stop_a_walk() {
    // Something is installed below `apps/node_modules/x`, but not `x`.
    let g = read_text(&v3(&[
        r#""":{}"#,
        r#""apps/web":{"name":"web","dependencies":{"x":"*"}}"#,
        r#""apps/node_modules/x/node_modules/y":{"version":"1.0.0"}"#,
        r#""node_modules/x":{"version":"3.0.0"}"#,
    ]));
    assert_eq!(edge_lines(&g), ["web@:3 > x@3.0.0:5 Normal"]);
}

#[test]
fn a_scoped_name_is_one_step_of_the_path() {
    let g = read_text(&v3(&[
        r#""":{"dependencies":{"@s/a":"*"}}"#,
        r#""node_modules/@s/a":{"version":"1.0.0","dependencies":{"b":"*"}}"#,
        r#""node_modules/@s/a/node_modules/b":{"version":"2.0.0"}"#,
        r#""node_modules/b":{"version":"1.0.0"}"#,
    ]));
    assert_eq!(
        edge_lines(&g),
        [
            "@:2 > @s/a@1.0.0:3 Normal",
            "@s/a@1.0.0:3 > b@2.0.0:4 Normal",
        ]
    );
}

#[test]
fn a_package_outside_the_root_never_uses_the_roots_folder() {
    let g = read_text(&v3(&[
        r#""":{}"#,
        r#""../lib":{"name":"lib","dependencies":{"near":"*","beside":"*","x":"*"}}"#,
        r#""../lib/node_modules/near":{"version":"1.0.0"}"#,
        r#""../node_modules/beside":{"version":"1.0.0"}"#,
        r#""node_modules/x":{"version":"3.0.0"}"#,
    ]));
    assert_eq!(
        edge_lines(&g),
        [
            "lib@:3 > near@1.0.0:4 Normal",
            "lib@:3 > beside@1.0.0:5 Normal",
        ]
    );
    assert_eq!(g.dangling, 1);
    assert_eq!(reasons(&g), edges_only(LockReason::Dangling));
}

#[test]
fn an_edge_to_a_link_goes_to_the_folder_it_points_at() {
    let g = read_text(&v3(&[
        r#""":{"dependencies":{"a":"*"}}"#,
        r#""node_modules/a":{"resolved":"packages/a","link":true}"#,
        r#""packages/a":{"name":"a","version":"0.1.0","dependencies":{"b":"*"}}"#,
        r#""packages/a/node_modules/b":{"version":"2.0.0"}"#,
        r#""node_modules/b":{"version":"1.0.0"}"#,
    ]));
    assert_eq!(
        edge_lines(&g),
        ["@:2 > a@0.1.0:4 Normal", "a@0.1.0:4 > b@2.0.0:5 Normal"]
    );
    assert_eq!(g.entries.len(), 4, "a link is not an entry");
}

#[test]
fn a_link_without_a_target_is_dangling() {
    for (kind, edges) in [("dependencies", 1), ("optionalDependencies", 1)] {
        let g = read_text(&v3(&[
            &format!(r#""":{{"{kind}":{{"a":"*"}}}}"#),
            r#""node_modules/a":{"resolved":"packages/a","link":true}"#,
        ]));
        assert_eq!(g.dangling, edges, "{kind}");
        assert_eq!(reasons(&g), both(LockReason::Dangling), "{kind}");
    }
    // Also when nothing states an edge to it, as for a workspace member.
    let g = read_text(&v3(&[
        r#""":{}"#,
        r#""node_modules/a":{"resolved":"packages/a","link":true}"#,
    ]));
    assert_eq!(reasons(&g), both(LockReason::Dangling));
    // A link to a link is not an entry either.
    let g = read_text(&v3(&[
        r#""":{}"#,
        r#""node_modules/a":{"resolved":"node_modules/b","link":true}"#,
        r#""node_modules/b":{"resolved":"","link":true}"#,
    ]));
    assert_eq!(reasons(&g), both(LockReason::Dangling));
}

#[test]
fn every_kind_of_edge() {
    let g = read_text(&v3(&[
        r#""":{"dependencies":{"n":"*","o":"*"},"optionalDependencies":{"o":"*"},"devDependencies":{"d":"*","p":"*"},"peerDependencies":{"p":"*","q":"*"},"peerDependenciesMeta":{"q":{"optional":true},"p":{"optional":false}}}"#,
        r#""node_modules/n":{"version":"1.0.0","devDependencies":{"d":"*","nowhere":"*"}}"#,
        r#""node_modules/o":{"version":"1.0.0"}"#,
        r#""node_modules/d":{"version":"1.0.0"}"#,
        r#""node_modules/p":{"version":"1.0.0"}"#,
        r#""node_modules/q":{"version":"1.0.0"}"#,
    ]));
    // `o` is optional although `dependencies` repeats it, `p` is a peer and
    // a dev dependency, and an installed package's dev dependencies are not
    // installed.
    assert_eq!(
        edge_lines(&g),
        [
            "@:2 > n@1.0.0:3 Normal",
            "@:2 > o@1.0.0:4 Optional",
            "@:2 > d@1.0.0:5 Dev",
            "@:2 > p@1.0.0:6 Peer",
            "@:2 > p@1.0.0:6 Dev",
            "@:2 > q@1.0.0:7 OptionalPeer",
        ]
    );
    assert_eq!(reasons(&g), READ);
}

#[test]
fn optional_and_peer_edges_need_no_target() {
    let g = read_text(&v3(&[
        r#""":{"optionalDependencies":{"o":"*"},"dependencies":{"o":"*"},"peerDependencies":{"p":"*"}}"#,
    ]));
    assert_eq!((g.dangling, reasons(&g)), (0, READ));
}

#[test]
fn a_missing_target_is_dangling_and_a_missing_name_makes_the_entries_partial() {
    for section in ["dependencies", "devDependencies"] {
        let root = format!(r#""":{{"{section}":{{"x":"*"}}}}"#);
        let g = read_text(&v3(&[&root]));
        assert_eq!((g.dangling, reasons(&g)), (1, both(LockReason::Dangling)));
        let elsewhere = r#""node_modules/y/node_modules/x":{"version":"1.0.0"}"#;
        let g = read_text(&v3(&[&root, elsewhere]));
        assert_eq!(
            (g.dangling, reasons(&g)),
            (1, edges_only(LockReason::Dangling))
        );
    }
    // Names are compared as entries have them.
    let g = read_text(&v3(&[
        r#""":{"dependencies":{"Real":"*"}}"#,
        r#""node_modules/y/node_modules/real":{"version":"1.0.0"}"#,
    ]));
    assert_eq!(
        (g.dangling, reasons(&g)),
        (1, edges_only(LockReason::Dangling))
    );
    // The name that counts is the package's, not that of an alias.
    let g = read_text(&v3(&[
        r#""":{"dependencies":{"x":"npm:real@1"}}"#,
        r#""node_modules/y/node_modules/x":{"version":"1.0.0"}"#,
    ]));
    assert_eq!(reasons(&g), both(LockReason::Dangling));
}

#[test]
fn an_alias_is_stored_as_the_package_it_stands_for() {
    let g = read_text(&v3(&[
        r#""":{"dependencies":{"x":"npm:@s/Real@^1"}}"#,
        r#""node_modules/x":{"name":"@s/Real","version":"1.0.0"}"#,
    ]));
    assert_eq!(entry_lines(&g), ["@:2", "@s/real@1.0.0:3"]);
    assert_eq!(edge_lines(&g), ["@:2 > @s/real@1.0.0:3 Normal"]);
    assert_eq!(reasons(&g), READ);
}

#[test]
fn a_folder_that_states_no_name_has_none() {
    let g = read_text(&v3(&[
        r#""":{}"#,
        r#""packages/secret":{"version":"1.0.0"}"#,
    ]));
    assert_eq!(entry_lines(&g), ["@:2", "@1.0.0:3"]);
    assert!(g.entries.iter().all(|e| e.source == EntrySource::Local));
    assert_eq!(reasons(&g), READ);
}

#[test]
fn flags_are_kept_as_stated() {
    let g = read_text(&v3(&[
        r#""":{}"#,
        r#""node_modules/a":{"version":"1.0.0","dev":true}"#,
        r#""node_modules/b":{"version":"1.0.0","optional":true,"peer":true}"#,
        r#""node_modules/c":{"version":"1.0.0","devOptional":true,"dev":false}"#,
    ]));
    let flags: Vec<_> = g.entries.iter().map(|e| e.flags).collect();
    assert_eq!(
        flags,
        [
            Some(0),
            Some(flag::DEV),
            Some(flag::OPTIONAL | flag::PEER),
            Some(flag::DEV_OPTIONAL),
        ]
    );
}

#[test]
fn only_the_kind_of_a_source_is_kept() {
    let g = read_text(&v3(&[
        r#""":{"dependencies":{"t":"https://u:secret@host.example/t.tgz","r":"https://host.example/other.tgz","w":"https://host.example/w.tgz#secret"}}"#,
        r#""node_modules/w":{"version":"1.0.0","resolved":"https://host.example/w.tgz"}"#,
        r##""node_modules/t":{"version":"1.0.0","resolved":"https://u:secret@host.example/t.tgz#x"}"##,
        r#""node_modules/r":{"version":"1.0.0","resolved":"https://registry.example/r/-/r-1.0.0.tgz"}"#,
        r#""node_modules/g":{"version":"1.0.0","resolved":"git+ssh://git@host.example/g.git#secret"}"#,
        r#""node_modules/h":{"version":"1.0.0","resolved":"https://codeload.github.com/o/h/tar.gz/secret"}"#,
        r#""node_modules/f":{"version":"1.0.0","resolved":"file:secret/f.tgz"}"#,
        r#""node_modules/n":{"version":"1.0.0"}"#,
        r#""node_modules/b":{"version":"1.0.0","resolved":false}"#,
        r#""node_modules/v":{"resolved":"git+ssh://git@host.example/v.git#secret"}"#,
    ]));
    let sources: Vec<_> = g.entries.iter().map(|e| e.source).collect();
    use EntrySource::{Git, Local, Other, Registry};
    // `r` was asked for by URL, but something else was installed.
    assert_eq!(
        sources,
        [
            Local, Other, Other, Registry, Git, Git, Local, Registry, Registry, Git
        ]
    );
    assert!(!format!("{g:?}").contains("secret"));
    assert_eq!(reasons(&g), READ);
}

// -------------------------------------------------------------- version 1

#[test]
fn version_1_resolves_in_its_own_packages_and_then_upwards() {
    let g = read_text(V1);
    assert_eq!(reasons(&g), READ);
    assert_eq!(g.format_version.as_deref(), Some("1"));
    assert_eq!(
        entry_lines(&g),
        [
            "leaf@1.0.0:7",
            "left@1.2.0:11",
            "leaf@3.0.0:15",
            "twin@2.0.0:18",
            "lint@5.0.0:24",
            "twin@2.0.0:28",
        ]
    );
    assert_eq!(
        edge_lines(&g),
        [
            "left@1.2.0:11 > twin@2.0.0:18 NotStated",
            "twin@2.0.0:18 > leaf@3.0.0:15 NotStated",
            "twin@2.0.0:28 > leaf@1.0.0:7 NotStated",
        ]
    );
    assert_eq!(g.entries[4].flags, Some(flag::DEV));
}

#[test]
fn an_ancient_version_1_file_does_not_state_its_edges() {
    for requires in ["", r#""requires":false,"#] {
        let text = format!(
            r#"{{"lockfileVersion":1,{requires}"dependencies":{{"a":{{"version":"1.0.0","requires":{{"a":"1"}}}}}}}}"#
        );
        let g = read_text(&text);
        assert_eq!(reasons(&g), edges_only(LockReason::EdgesNotStated));
        assert_eq!((g.entries.len(), g.edges.len()), (1, 0));
    }
}

#[test]
fn version_1_sources_and_aliases() {
    let g = read_text(&v1(&[
        r#""x":{"version":"npm:@s/real@1.0.0"}"#,
        r#""g":{"version":"git+https://host.example/g.git#secret","from":"g@secret"}"#,
        r#""h":{"version":"github:o/h#secret"}"#,
        r#""t":{"version":"https://host.example/secret.tgz"}"#,
        r#""f":{"version":"file:../secret"}"#,
    ]));
    assert_eq!(
        entry_lines(&g),
        ["@s/real@1.0.0:2", "g@:3", "h@:4", "t@:5", "f@:6"]
    );
    let sources: Vec<_> = g.entries.iter().map(|e| e.source).collect();
    use EntrySource::{Git, Local, Other, Registry};
    assert_eq!(sources, [Registry, Git, Git, Other, Local]);
    assert!(!format!("{g:?}").contains("secret"));
    assert_eq!(reasons(&g), READ);
}

#[test]
fn version_1_reads_on_below_an_entry_it_skips() {
    let g = read_text(&v1(&[
        r#""a":{"dependencies":{"b":{"version":"1.0.0"}}}"#,
        r#""c":{"version":"1.0.0","requires":{"a":"*","nowhere":"*"}}"#,
        r#""d":{"version":"1.0.0","requires":["a"]}"#,
        r#""e":{"version":"1.0.0","dependencies":7}"#,
    ]));
    assert_eq!(
        entry_lines(&g),
        ["b@1.0.0:2", "c@1.0.0:3", "d@1.0.0:4", "e@1.0.0:5"]
    );
    assert_eq!((g.skipped, g.dangling), (3, 1));
    assert_eq!(reasons(&g), both(LockReason::LinesSkipped));
}

// -------------------------------------------------- nothing passes as read

#[test]
fn a_version_without_a_fixture_is_not_read() {
    for version in ["0", "4", "3.5", "-1", "\"3\"", "null", "[3]"] {
        let text = V3.replace(
            "\"lockfileVersion\": 3",
            &format!("\"lockfileVersion\": {version}"),
        );
        assert_ne!(text, V3);
        let g = read_text(&text);
        assert_eq!(
            reasons(&g),
            both(LockReason::UnsupportedVersion),
            "{version}"
        );
        assert!(g.entries.is_empty() && g.edges.is_empty());
    }
    let g = read_text(r#"{"packages":{"":{}}}"#);
    assert_eq!(reasons(&g), both(LockReason::UnsupportedVersion));
    let g = read_text(&format!(
        r#"{{"lockfileVersion":{},"packages":{{}}}}"#,
        "9".repeat(65)
    ));
    assert_eq!(reasons(&g), both(LockReason::UnsupportedVersion));
    assert_eq!(g.format_version, None);
}

#[test]
fn a_missing_or_wrong_list_is_not_read() {
    for text in [
        r#"{"lockfileVersion":3}"#,
        r#"{"lockfileVersion":2,"dependencies":{"a":{"version":"1.0.0"}}}"#,
        r#"{"lockfileVersion":3,"packages":[]}"#,
        r#"{"lockfileVersion":3,"packages":null}"#,
        r#"{"lockfileVersion":1,"requires":true,"dependencies":null}"#,
        r#"{"lockfileVersion":1,"packages":{}}"#,
        r#"{"lockfileVersion":1,"requires":true,"dependencies":[]}"#,
        r#"{"lockfileVersion":1,"requires":true,"dependencies":{},"packages":{}}"#,
        r#"[]"#,
        "",
    ] {
        let g = read_text(text);
        assert_eq!(reasons(&g), both(LockReason::ParseError), "{text}");
    }
}

#[test]
fn a_version_1_file_without_dependencies_is_read_and_empty() {
    // npm writes this for a project that depends on nothing.
    for text in [
        r#"{"name":"shop","version":"1.0.0","lockfileVersion":1}"#,
        r#"{"lockfileVersion":1,"requires":true}"#,
    ] {
        let g = read_text(text);
        assert_eq!((g.entries.len(), reasons(&g)), (0, READ), "{text}");
    }
}

#[test]
fn a_list_without_the_root_is_partial_unless_it_is_empty() {
    // npm writes an empty list for a folder without a `package.json`.
    assert_eq!(reasons(&read_text(&v3(&[]))), READ);
    let g = read_text(&v3(&[r#""node_modules/a":{"version":"1.0.0"}"#]));
    assert_eq!(reasons(&g), both(LockReason::LinesSkipped));
}

#[test]
fn a_broken_entry_is_skipped_and_said() {
    let long = format!(r#""node_modules/a":{{"version":"{}"}}"#, "1".repeat(257));
    let name = format!(
        r#""node_modules/{}":{{"version":"1.0.0"}}"#,
        "a".repeat(513)
    );
    for broken in [
        r#""node_modules/a":7"#,
        r#""node_modules/a":{}"#,
        r#""node_modules/a":{"optional":true}"#,
        r#""node_modules/a":{"version":1}"#,
        r#""node_modules/a":{"version":""}"#,
        r#""node_modules/a":{"version":"https://u:secret@host.example/a.tgz"}"#,
        r#""node_modules/a":{"version":"1.0.0","dev":"yes"}"#,
        r#""node_modules/a":{"version":"1.0.0","name":7}"#,
        r#""node_modules/a":{"version":"1.0.0","name":""}"#,
        r#""node_modules/a":{"version":"1.0.0","resolved":7}"#,
        r#""node_modules/a":{"link":true}"#,
        r#""node_modules/a":{"link":"yes","resolved":"b"}"#,
        r#""node_modules/a b":{"version":"1.0.0"}"#,
        r#""node_modules":{"version":"1.0.0"}"#,
        r#""node_modules/":{"version":"1.0.0"}"#,
        r#""node_modules/@s":{"version":"1.0.0"}"#,
        r#""node_modules/..":{"version":"1.0.0"}"#,
        r#""/node_modules/a":{"version":"1.0.0"}"#,
        r#""C:/x/node_modules/a":{"version":"1.0.0"}"#,
        r#""a//node_modules/a":{"version":"1.0.0"}"#,
        r#""a/../node_modules/a":{"version":"1.0.0"}"#,
        long.as_str(),
        name.as_str(),
    ] {
        let g = read_text(&v3(&[
            r#""":{}"#,
            broken,
            r#""node_modules/z":{"version":"1.0.0"}"#,
        ]));
        assert_eq!(reasons(&g), both(LockReason::LinesSkipped), "{broken}");
        assert_eq!(entry_lines(&g), ["@:2", "z@1.0.0:4"], "{broken}");
        assert_eq!(g.skipped, 1, "{broken}");
    }
}

#[test]
fn text_that_is_no_version_is_not_kept() {
    for version in [
        "tok secret",
        "..\\\\home\\\\secret",
        "1.0\\u0000",
        "1.0\\n",
        "secret=1",
        "1_0",
    ] {
        for text in [
            v3(&[
                r#""":{}"#,
                &format!(r#""node_modules/a":{{"version":"{version}"}}"#),
            ]),
            v1(&[&format!(r#""a":{{"version":"{version}"}}"#)]),
            v1(&[&format!(r#""a":{{"version":"npm:b@{version}"}}"#)]),
        ] {
            let g = read_text(&text);
            assert_eq!(reasons(&g), both(LockReason::LinesSkipped), "{text}");
            assert_eq!(g.skipped, 1, "{text}");
        }
    }
    for version in ["1.0.0-beta.1+build.5", "0.0.0-2020-x", "1.0"] {
        let g = read_text(&v1(&[&format!(r#""a":{{"version":"{version}"}}"#)]));
        assert_eq!(entry_lines(&g), [format!("a@{version}:2")]);
    }
}

#[test]
fn an_edge_to_a_skipped_entry_does_not_go_to_another_one() {
    let key = format!("{}/x", "d".repeat(4096 - 2));
    let below = format!(r#""{key}/node_modules/a":{{"version":"2.0.0"}}"#);
    let from = format!(r#""{key}":{{"dependencies":{{"a":"*"}}}}"#);
    for (from, skipped) in [
        // Its version is missing.
        (
            r#""x":{"dependencies":{"a":"*"}}"#,
            r#""x/node_modules/a":{}"#,
        ),
        // Its key is over the cap, that of its parent is not.
        (from.as_str(), below.as_str()),
    ] {
        let g = read_text(&v3(&[
            r#""":{}"#,
            from,
            skipped,
            r#""node_modules/a":{"version":"1.0.0"}"#,
        ]));
        assert_eq!(edge_lines(&g), [""; 0]);
        assert_eq!(g.entries.len(), 3);
        assert_eq!(reasons(&g), both(LockReason::LinesSkipped));
    }
}

#[test]
fn a_broken_section_costs_edges_only() {
    for root in [
        r#""":{"dependencies":["a"]}"#,
        r#""":{"dependencies":{"a":7}}"#,
        r#""":{"peerDependencies":{"a":"*"},"peerDependenciesMeta":7}"#,
        r#""":{"peerDependencies":{"a":"*"},"peerDependenciesMeta":{"a":{"optional":"yes"}}}"#,
    ] {
        let g = read_text(&v3(&[root, r#""node_modules/a":{"version":"1.0.0"}"#]));
        assert_eq!(reasons(&g), edges_only(LockReason::LinesSkipped), "{root}");
        assert_eq!(g.skipped, 1, "{root}");
    }
}

#[test]
fn a_repeated_key_is_partial_and_the_last_one_counts() {
    let g = read_text(&v3(&[
        r#""":{}"#,
        r#""node_modules/a":{"version":"1.0.0"}"#,
        r#""node_modules/a":{"version":"2.0.0"}"#,
    ]));
    assert_eq!(entry_lines(&g), ["@:2", "a@2.0.0:4"]);
    assert_eq!(
        (g.skipped, reasons(&g)),
        (1, both(LockReason::LinesSkipped))
    );
    // Written differently, and in an object with many keys.
    let mut many: Vec<String> = (0..40)
        .map(|i| format!(r#""node_modules/p{i}":{{"version":"1.0.0"}}"#))
        .collect();
    many.push(r#""node_modules/\u00707":{"version":"2.0.0"}"#.to_string());
    many.push(r#""":{}"#.to_string());
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    let g = read_text(&v3(&many));
    assert_eq!((g.entries.len(), g.skipped), (41, 1));
    assert_eq!(reasons(&g), both(LockReason::LinesSkipped));
}

#[test]
fn a_byte_order_mark_is_not_content() {
    for text in [V1, V2, V3] {
        assert_eq!(read_text(&format!("\u{feff}{text}")), read_text(text));
    }
    // One, at the start.
    let g = read_text(&format!("\u{feff}\u{feff}{V3}"));
    assert_eq!(reasons(&g), both(LockReason::ParseError));
}

#[test]
fn a_cut_file_is_never_read() {
    for text in [V1, V2, V3] {
        let whole = text.trim_end().len();
        for end in 0..whole {
            let g = read_text(&text[..end]);
            assert_eq!(reasons(&g), both(LockReason::ParseError), "cut at {end}");
        }
    }
}

#[test]
fn text_that_is_not_json_is_not_read() {
    let conflict = V3.replace(
        "    \"node_modules/lint\"",
        "<<<<<<< ours\n    \"node_modules/lint\"",
    );
    for text in [
        conflict.as_str(),
        "{\"lockfileVersion\":3,\"packages\":{\"\":{},}}",
        "{\"lockfileVersion\":3,\"packages\":{\"\":{} \"a\":{}}}",
        "{\"lockfileVersion\":3,\"packages\":{\"\":{}}} x",
        "{\"lockfileVersion\":3,\"packages\":{\"\":{\"name\":\"\\ud800\"}}}",
        "{\"lockfileVersion\":3,\"packages\":{\"\":{\"x\":01}}}",
    ] {
        let g = read_text(text);
        assert_eq!(reasons(&g), both(LockReason::ParseError), "{text}");
    }
    let g = read(b"{\"\xff\":1}", &Limits::DEFAULT, &LockCaps::DEFAULT);
    assert_eq!(reasons(&g), both(LockReason::NotUtf8));
}

// ---------------------------------------------------------- hostile files

#[test]
fn nesting_is_capped() {
    // `packages` is the second level, an entry the third.
    let nested = |levels: usize| {
        let inner = format!("{}{}", "[".repeat(levels), "]".repeat(levels));
        read_text(&v3(&[&format!(r#""":{{"x":{inner}}}"#)]))
    };
    assert_eq!(reasons(&nested(61)), READ);
    assert_eq!(reasons(&nested(62)), both(LockReason::DepthCap));
    // Far deeper than any stack.
    assert_eq!(reasons(&nested(2_000_000)), both(LockReason::DepthCap));
    let mut text = String::from(r#"{"lockfileVersion":1,"requires":true"#);
    for _ in 0..100_000 {
        text.push_str(r#","dependencies":{"a":{"version":"1.0.0""#);
    }
    assert_eq!(reasons(&read_text(&text)), both(LockReason::DepthCap));
}

#[test]
fn too_many_entries_leave_none() {
    let caps = LockCaps {
        entries: 2,
        ..LockCaps::DEFAULT
    };
    let a = r#""node_modules/a":{"version":"1.0.0"}"#;
    let b = r#""node_modules/b":{"version":"1.0.0"}"#;
    let link = r#""node_modules/c":{"resolved":"","link":true}"#;
    let (g, _) = read_with(&v3(&[r#""":{}"#, a, link]), caps);
    assert_eq!((g.entries.len(), reasons(&g)), (2, READ));
    let (g, _) = read_with(&v3(&[r#""":{}"#, a, b]), caps);
    assert_eq!(
        (g.entries.len(), reasons(&g)),
        (0, both(LockReason::EntryCap))
    );
    let one = r#""a":{"version":"1.0.0","dependencies":{"b":{"version":"1.0.0"}}}"#;
    let (g, _) = read_with(&v1(&[one]), caps);
    assert_eq!((g.entries.len(), reasons(&g)), (2, READ));
    let (g, _) = read_with(&v1(&[one, r#""c":{"version":"1.0.0"}"#]), caps);
    assert_eq!(reasons(&g), both(LockReason::EntryCap));
}

#[test]
fn too_many_edges_leave_the_entries_and_what_they_lack() {
    let caps = LockCaps {
        edges: 2,
        ..LockCaps::DEFAULT
    };
    let a = r#""node_modules/a":{"version":"1.0.0","dependencies":{"a":"*","b":"*"}}"#;
    let b = |deps: &str| format!(r#""node_modules/b":{{"version":"1.0.0","dependencies":{deps}}}"#);
    let (g, _) = read_with(&v3(&[r#""":{}"#, a, &b("{}")]), caps);
    assert_eq!((g.edges.len(), reasons(&g)), (2, READ));
    let (g, _) = read_with(&v3(&[r#""":{}"#, a, &b(r#"{"a":"*"}"#)]), caps);
    assert_eq!((g.entries.len(), g.edges.len()), (3, 0));
    assert_eq!(reasons(&g), edges_only(LockReason::EdgeCap));
    // A package that is missing is noticed past the cap too.
    let (g, _) = read_with(&v3(&[r#""":{}"#, a, &b(r#"{"a":"*","c":"*"}"#)]), caps);
    assert_eq!(
        reasons(&g),
        (Some(LockReason::Dangling), Some(LockReason::EdgeCap))
    );
    assert_eq!(g.status().entries_state(), LockState::Partial);
}

/// `depth` packages inside each other, the innermost of which asks `edges`
/// times for something that only the root has, under a name of its own.
fn deep(depth: usize, edges: usize) -> String {
    let mut lines = vec![r#""":{}"#.to_string()];
    for i in 0..edges {
        lines.push(format!(r#""node_modules/x{i}":{{"version":"1.0.0"}}"#));
    }
    let mut key = String::new();
    for i in 0..depth {
        key.push_str(if i == 0 {
            "node_modules/d"
        } else {
            "/node_modules/d"
        });
        let deps: Vec<String> = (0..edges).map(|i| format!(r#""x{i}":"*""#)).collect();
        let deps = if i + 1 == depth {
            deps.join(",")
        } else {
            String::new()
        };
        lines.push(format!(
            r#""{key}":{{"version":"1.0.0","dependencies":{{{deps}}}}}"#
        ));
    }
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    v3(&lines)
}

#[test]
fn one_walk_has_a_level_cap() {
    // The innermost folder holds nothing, so `depth` folders are visited.
    let (g, lookups) = read_with(&deep(128, 1), LockCaps::DEFAULT);
    assert_eq!((g.edges.len(), lookups, reasons(&g)), (1, 128, READ));
    let (g, lookups) = read_with(&deep(129, 1), LockCaps::DEFAULT);
    assert_eq!((g.edges.len(), lookups, g.dangling), (0, 128, 1));
    assert_eq!(reasons(&g), edges_only(LockReason::Dangling));
    // An optional edge that was not followed to the end is not "absent".
    let optional = deep(129, 1).replace(
        "\"dependencies\":{\"x0\"",
        "\"optionalDependencies\":{\"x0\"",
    );
    let (g, _) = read_with(&optional, LockCaps::DEFAULT);
    assert_eq!(
        (g.dangling, reasons(&g)),
        (1, edges_only(LockReason::Dangling))
    );
}

#[test]
fn all_walks_together_have_a_lookup_cap() {
    let caps = LockCaps {
        walk_lookups: 1_000,
        ..LockCaps::DEFAULT
    };
    let (g, lookups) = read_with(&deep(100, 10), caps);
    assert_eq!((g.edges.len(), lookups, reasons(&g)), (10, 1_000, READ));
    let (g, lookups) = read_with(&deep(100, 5_000), caps);
    assert_eq!((g.entries.len(), g.edges.len(), lookups), (5_101, 0, 1_000));
    assert_eq!(reasons(&g), edges_only(LockReason::EdgeCap));
}

#[test]
fn a_key_over_the_cap_is_skipped() {
    // One key of 1 MB with 50,000 edges.
    let key = "a/".repeat(500_000) + "a";
    let deps: Vec<String> = (0..50_000).map(|i| format!(r#""x{i}":"*""#)).collect();
    let text = v3(&[
        r#""":{}"#,
        &format!(r#""{key}":{{"dependencies":{{{}}}}}"#, deps.join(",")),
        r#""node_modules/x1":{"version":"1.0.0"}"#,
    ]);
    let (g, lookups) = read_with(&text, LockCaps::DEFAULT);
    assert_eq!((g.entries.len(), g.skipped, lookups), (2, 1, 0));
    assert_eq!(reasons(&g), both(LockReason::LinesSkipped));
}

#[test]
fn a_version_1_key_over_the_cap_is_skipped() {
    let key = "k".repeat(LockCaps::DEFAULT.key_bytes + 1);
    let g = read_text(&v1(&[
        &format!(
            r#""{key}":{{"version":"npm:real@1.0.0","dependencies":{{"b":{{"version":"1.0.0"}}}}}}"#
        ),
        r#""a":{"version":"1.0.0"}"#,
    ]));
    assert_eq!(entry_lines(&g), ["b@1.0.0:2", "a@1.0.0:3"]);
    assert_eq!(
        (reasons(&g), g.skipped),
        (both(LockReason::LinesSkipped), 1)
    );
    // At the cap it is an entry.
    let g = read_text(&v1(&[&format!(
        r#""{}":{{"version":"npm:real@1.0.0"}}"#,
        &key[1..]
    )]));
    assert_eq!(
        (entry_lines(&g), reasons(&g)),
        (vec!["real@1.0.0:2".into()], READ)
    );
}

#[test]
fn folders_that_hold_nothing_cost_no_lookups() {
    // A key just under the cap, with 2,000 folders above it.
    let key = "a/".repeat(2_000) + "a";
    let deps: Vec<String> = (0..1_000).map(|i| format!(r#""x{i}":"*""#)).collect();
    let mut lines = vec![
        r#""":{}"#.to_string(),
        format!(r#""{key}":{{"dependencies":{{{}}}}}"#, deps.join(",")),
    ];
    for i in 0..1_000 {
        lines.push(format!(r#""node_modules/x{i}":{{"version":"1.0.0"}}"#));
    }
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    let (g, lookups) = read_with(&v3(&lines), LockCaps::DEFAULT);
    assert_eq!((g.edges.len(), lookups, reasons(&g)), (1_000, 1_000, READ));
}

#[test]
fn a_link_or_an_address_can_be_long() {
    let up = "../".repeat(1_000_000) + "x";
    let g = read_text(&v3(&[
        r#""":{}"#,
        &format!(r#""node_modules/a":{{"link":true,"resolved":"{up}"}}"#),
    ]));
    assert_eq!(reasons(&g), both(LockReason::Dangling));

    let address = "https://host.example/".to_string() + &"a".repeat(2_000_000);
    let mut lines = vec![
        r#""":{}"#.to_string(),
        format!(r#""node_modules/a":{{"version":"1.0.0","resolved":"{address}"}}"#),
    ];
    for i in 0..50_000 {
        lines.push(format!(
            r#""node_modules/b{i}":{{"version":"1.0.0","dependencies":{{"a":"https://x"}}}}"#
        ));
    }
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    let g = read_text(&v3(&lines));
    assert_eq!((g.edges.len(), reasons(&g)), (50_000, READ));
}

#[test]
fn cycles_are_legal() {
    let g = read_text(&v3(&[
        r#""":{"dependencies":{"a":"*"}}"#,
        r#""node_modules/a":{"version":"1.0.0","dependencies":{"b":"*","a":"*"}}"#,
        r#""node_modules/b":{"version":"1.0.0","peerDependencies":{"a":"*"}}"#,
    ]));
    assert_eq!((g.edges.len(), reasons(&g)), (4, READ));
}

/// A lockfile that a package brings decides on the packages below it, and on
/// no others: not on itself, and not on what a folder in it has installed.
#[test]
fn only_packages_below_a_lockfile_are_locked_by_it() {
    let mut places = Places::new();
    let mut at = |path| places.add(path).expect("a path").0;
    let a = at("node_modules/a");
    let below = [
        "node_modules/a/node_modules/b",
        "node_modules/a/node_modules/b/node_modules/c",
    ]
    .map(&mut at);
    let others = [
        "node_modules/a",
        "node_modules/a/folder",
        "node_modules/a/folder/node_modules/b",
        "node_modules/b",
        "folder",
    ]
    .map(&mut at);
    places.set_locks_below(a);
    places.finish();
    assert_eq!(below.map(|f| places.is_locked_above(f)), [true; 2]);
    assert_eq!(others.map(|f| places.is_locked_above(f)), [false; 5]);
}
