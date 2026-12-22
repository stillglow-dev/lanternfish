//! Tests of the Cargo reader: one per rule, then hostile files.

use super::super::tests::{edge_lines, entry_lines, reasons};
use super::super::{EntrySource, flag};
use super::*;

const V1: &str = include_str!("../fixtures/cargo-v1.lock");
const V2: &str = include_str!("../fixtures/cargo-v2.lock");
const V3: &str = include_str!("../fixtures/cargo-v3.lock");
const V4: &str = include_str!("../fixtures/cargo-v4.lock");

const INDEX: &str = "registry+https://registry.example/index";
const OTHER: &str = "sparse+https://other.example/index/";

fn read_text(text: &str) -> LockGraph {
    read(text.as_bytes(), &Limits::DEFAULT, &LockCaps::DEFAULT)
}

/// One `[[package]]` of five lines and a blank one.
fn package(name: &str, version: &str, source: &str, deps: &[&str]) -> String {
    let source = match source {
        "" => String::new(),
        s => format!("source = \"{s}\""),
    };
    format!(
        "[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n{source}\ndependencies = {deps:?}\n\n"
    )
}

/// A version 3 file; the first package's name is on line 3.
fn v3(packages: &[String]) -> String {
    format!("version = 3\n{}", packages.concat())
}

const READ: (Option<LockReason>, Option<LockReason>) = (None, None);

fn both(why: LockReason) -> (Option<LockReason>, Option<LockReason>) {
    (Some(why), Some(why))
}

fn edges_only(why: LockReason) -> (Option<LockReason>, Option<LockReason>) {
    (None, Some(why))
}

// --------------------------------------------------------------- versions

#[test]
fn versions_3_and_4_are_read_with_their_lines() {
    for (text, version) in [(V3, "3"), (V4, "4")] {
        let g = read_text(text);
        assert_eq!(reasons(&g), READ);
        assert_eq!(g.format_version.as_deref(), Some(version));
        assert_eq!(
            entry_lines(&g),
            [
                "leaf@1.0.0:6",
                "leaf@2.0.0:12",
                "shop@0.1.0:18",
                "twin-set@0.2.0:26",
            ]
        );
        assert_eq!(
            edge_lines(&g),
            [
                "shop@0.1.0:18 > leaf@1.0.0:6 NotStated",
                "shop@0.1.0:18 > twin-set@0.2.0:26 NotStated",
                "twin-set@0.2.0:26 > leaf@2.0.0:12 NotStated",
            ]
        );
        assert!(g.entries.iter().all(|e| e.flags.is_none()));
    }
}

#[test]
fn a_file_without_a_version_is_read() {
    let g = read_text(V2);
    assert_eq!((reasons(&g), g.format_version.as_deref()), (READ, None));
    assert_eq!(edge_lines(&g), ["shop@0.1.0:10 > leaf@1.0.0:4 NotStated"]);
}

#[test]
fn the_old_root_table_is_one_more_package() {
    let g = read_text(V1);
    assert_eq!((reasons(&g), g.format_version.as_deref()), (READ, None));
    assert_eq!(
        entry_lines(&g),
        ["shop@0.1.0:2", "leaf@1.0.0:10", "tool@0.3.0:15"]
    );
    // The reference to `tool` leaves out `?branch=master` and the commit.
    assert_eq!(
        edge_lines(&g),
        [
            "shop@0.1.0:2 > leaf@1.0.0:10 NotStated",
            "shop@0.1.0:2 > tool@0.3.0:15 NotStated",
            "tool@0.3.0:15 > leaf@1.0.0:10 NotStated",
        ]
    );
    // Entries follow the file, also where the table comes last.
    let g = read_text(&format!(
        "{}[root]\nname = \"shop\"\nversion = \"0.1.0\"\n",
        package("a", "1.0.0", INDEX, &[])
    ));
    assert_eq!(entry_lines(&g), ["a@1.0.0:2", "shop@0.1.0:8"]);
}

#[test]
fn a_version_without_a_fixture_is_not_read() {
    // Cargo refuses 1 and 2 as well: files of those versions state none.
    for version in ["0", "1", "2", "5", "33", "\"3\"", "true", "[3]", "3.0"] {
        let text = V3.replacen("version = 3", &format!("version = {version}"), 1);
        assert_ne!(text, V3);
        let g = read_text(&text);
        assert_eq!(
            reasons(&g),
            both(LockReason::UnsupportedVersion),
            "{version}"
        );
        assert!(g.entries.is_empty() && g.edges.is_empty());
    }
    let long = V3.replacen("version = 3", &format!("version = {}", "9".repeat(65)), 1);
    let g = read_text(&long);
    assert_eq!(reasons(&g), both(LockReason::UnsupportedVersion));
    assert_eq!(g.format_version, None);
}

#[test]
fn a_version_that_is_no_number_is_not_kept() {
    for word in ["ghp_abcdefSECRET", "3x", "-3", "3.0"] {
        let g = read_text(&V3.replacen("version = 3", &format!("version = {word}"), 1));
        assert_eq!(reasons(&g), both(LockReason::UnsupportedVersion), "{word}");
        assert_eq!(g.format_version, None, "{word}");
    }
    let g = read_text(&V3.replacen("version = 3", "version = 5", 1));
    assert_eq!(g.format_version.as_deref(), Some("5"));
}

// ------------------------------------------------------------- references

/// The edges and the count of dangling ones of `shop`, which has this one
/// reference, in a file with these packages.
fn refer(reference: &str, packages: &[String]) -> (Vec<String>, u64, LockGraph) {
    let mut all = packages.to_vec();
    all.push(package("shop", "0.1.0", "", &[reference]));
    let g = read_text(&v3(&all));
    let edges = edge_lines(&g)
        .iter()
        .map(|e| e.split(" > ").nth(1).unwrap_or("").to_string())
        .collect();
    (edges, g.dangling, g)
}

#[test]
fn a_name_alone_needs_one_version() {
    let one = package("a", "1.0.0", INDEX, &[]);
    let two = package("a", "2.0.0", INDEX, &[]);
    let (edges, dangling, g) = refer("a", std::slice::from_ref(&one));
    assert_eq!((edges, dangling), (vec!["a@1.0.0:3 NotStated".into()], 0));
    assert_eq!(reasons(&g), READ);
    let (edges, dangling, g) = refer("a", &[one, two]);
    assert_eq!((edges.len(), dangling), (0, 1));
    assert_eq!(reasons(&g), edges_only(LockReason::Dangling));
}

#[test]
fn a_reference_without_a_target_is_dangling() {
    let one = package("a", "1.0.0", INDEX, &[]);
    let (edges, dangling, g) = refer("a 2.0.0", std::slice::from_ref(&one));
    assert_eq!((edges.len(), dangling), (0, 1));
    assert_eq!(reasons(&g), edges_only(LockReason::Dangling));
    let (edges, dangling, g) = refer("b", &[one]);
    assert_eq!((edges.len(), dangling), (0, 1));
    assert_eq!(reasons(&g), both(LockReason::Dangling));
}

#[test]
fn a_source_in_the_reference_must_match() {
    let two = [
        package("a", "1.0.0", INDEX, &[]),
        package("a", "1.0.0", OTHER, &[]),
    ];
    let (edges, ..) = refer(&format!("a 1.0.0 ({OTHER})"), &two);
    assert_eq!(edges, ["a@1.0.0:9 NotStated"]);
    let (edges, dangling, _) = refer(&format!("a 1.0.0 ({OTHER})"), &two[..1]);
    assert_eq!((edges.len(), dangling), (0, 1));
    // The commit is only on the entry.
    let git = [package(
        "a",
        "1.0.0",
        "git+https://git.example/a?tag=x#0123",
        &[],
    )];
    let (edges, ..) = refer("a 1.0.0 (git+https://git.example/a?tag=x)", &git);
    assert_eq!(edges.len(), 1);
    let (edges, ..) = refer("a 1.0.0 (git+https://git.example/a?tag=y)", &git);
    assert_eq!(edges.len(), 0);
}

#[test]
fn the_master_branch_may_be_left_out_only_without_a_version_field() {
    let git = [package(
        "a",
        "1.0.0",
        "git+https://git.example/a?branch=master#0123",
        &[],
    )];
    let (edges, dangling, g) = refer("a 1.0.0 (git+https://git.example/a)", &git);
    assert_eq!((edges.len(), dangling), (0, 1));
    assert_eq!(reasons(&g), edges_only(LockReason::Dangling));
    // The same without the field is in the version 1 fixture.
}

#[test]
fn without_a_source_the_local_package_is_meant() {
    let local = package("a", "1.0.0", "", &[]);
    let index = package("a", "1.0.0", INDEX, &[]);
    let other = package("a", "1.0.0", OTHER, &[]);
    let (edges, ..) = refer("a 1.0.0", &[index.clone(), local.clone()]);
    assert_eq!(edges, ["a@1.0.0:9 NotStated"]);
    let (edges, ..) = refer("a", &[index.clone(), local]);
    assert_eq!(edges, ["a@1.0.0:9 NotStated"]);
    let (edges, dangling, g) = refer("a 1.0.0", &[index, other]);
    assert_eq!((edges.len(), dangling), (0, 1));
    assert_eq!(reasons(&g), edges_only(LockReason::Dangling));
}

#[test]
fn names_are_looked_up_as_written_and_stored_normalised() {
    let two = [
        package("a_b", "1.0.0", INDEX, &[]),
        package("a-b", "2.0.0", INDEX, &[]),
    ];
    let (edges, _, g) = refer("a_b", &two);
    assert_eq!(edges, ["a-b@1.0.0:3 NotStated"]);
    assert_eq!(reasons(&g), READ);
}

#[test]
fn a_replaced_package_passes_its_edges_on() {
    let replaced = format!(
        "[[package]]\nname = \"a\"\nversion = \"1.0.0\"\nsource = \"{INDEX}\"\nreplace = \"a 1.0.0 (git+https://git.example/a)\"\n\n"
    );
    let new = package("a", "1.0.0", "git+https://git.example/a#0123", &["b"]);
    let b = package("b", "1.0.0", INDEX, &[]);
    let by = format!("a 1.0.0 ({INDEX})");
    let (_, dangling, g) = refer(&by, &[replaced.clone(), new.clone(), b.clone()]);
    assert_eq!((dangling, reasons(&g)), (0, READ));
    assert_eq!(
        edge_lines(&g),
        [
            "a@1.0.0:9 > b@1.0.0:15 NotStated",
            "shop@0.1.0:21 > a@1.0.0:9 NotStated",
        ]
    );
    assert_eq!(g.entries[0].flags, Some(flag::REPLACED));
    assert_eq!(g.entries[1].flags, None);

    // The replacement is missing.
    let (edges, dangling, g) = refer(&by, std::slice::from_ref(&replaced));
    assert_eq!((edges.len(), dangling), (0, 1));
    assert_eq!(reasons(&g), edges_only(LockReason::Dangling));

    // The replacement is replaced as well, which Cargo does not follow.
    let again = "[[package]]\nname = \"a\"\nversion = \"1.0.0\"\nsource = \"git+https://git.example/a\"\nreplace = \"b\"\n\n";
    let (edges, dangling, g) = refer(&by, &[replaced.clone(), again.into(), b.clone()]);
    assert_eq!((edges.len(), dangling), (0, 1));
    assert_eq!(reasons(&g), edges_only(LockReason::Dangling));

    // It states dependencies, which Cargo never writes.
    let odd = replaced.replace("replace =", "dependencies = [\"b\"]\nreplace =");
    let (_, _, g) = refer(&by, &[odd, new, b]);
    assert_eq!(reasons(&g), edges_only(LockReason::LinesSkipped));
    assert_eq!(g.edges.len(), 2);
}

#[test]
fn only_the_kind_of_a_source_is_kept() {
    let g = read_text(&v3(&[
        package("a", "1.0.0", INDEX, &[]),
        package("b", "1.0.0", "sparse+https://u:secret@host.example/", &[]),
        package(
            "c",
            "1.0.0",
            "git+https://u:secret@host.example/c#0123",
            &[],
        ),
        package("d", "1.0.0", "", &[]),
        package("e", "1.0.0", "path+file:///secret/e", &[]),
    ]));
    let sources: Vec<_> = g.entries.iter().map(|e| e.source).collect();
    use EntrySource::{Git, Local, Registry};
    assert_eq!(sources, [Registry, Registry, Git, Local, Local]);
    assert!(!format!("{g:?}").contains("secret"));
    assert_eq!(reasons(&g), READ);
}

#[test]
fn unused_patches_are_not_entries() {
    let g = read_text(&format!(
        "{V3}\n[[patch.unused]]\nname = \"unused\"\nversion = \"1.0.0\"\n"
    ));
    assert_eq!((g.entries.len(), reasons(&g)), (4, READ));
}

// -------------------------------------------------- nothing passes as read

#[test]
fn a_file_without_packages_is_not_read() {
    for text in [
        "",
        "version = 3\n",
        "version = 3\npackage = []\n",
        "version = 3\npackage = 7\n",
        "version = 3\n[package]\nname = \"a\"\nversion = \"1.0.0\"\n",
        "version = 3\nroot = 7\n",
        "version = 3\n[[root]]\nname = \"a\"\nversion = \"1.0.0\"\n",
    ] {
        let g = read_text(text);
        assert_eq!(reasons(&g), both(LockReason::ParseError), "{text}");
    }
}

#[test]
fn a_broken_package_is_skipped_and_said() {
    let long = format!("name = \"a\"\nversion = \"{}\"", "1".repeat(257));
    for broken in [
        "version = \"1.0.0\"",
        "name = \"a\"",
        "name = 7\nversion = \"1.0.0\"",
        "name = \"a\"\nversion = 1",
        "name = \"a\"\nversion = \"\"",
        "name = \"a\"\nversion = \"https://host.example\"",
        "name = \"a b\"\nversion = \"1.0.0\"",
        "name = \"\"\nversion = \"1.0.0\"",
        "name = \"a\"\nversion = \"1.0.0\"\nsource = 7",
        "name = \"a\"\nversion = \"1.0.0\"\nsource = \"odd+https://host.example\"",
        "name = \"a\"\nversion = \"1.0.0\"\nreplace = 7",
        long.as_str(),
    ] {
        let g = read_text(&format!(
            "{}\n[[package]]\n{broken}\n",
            v3(&[package("z", "1.0.0", INDEX, &[])])
        ));
        assert_eq!(reasons(&g), both(LockReason::LinesSkipped), "{broken}");
        assert_eq!((entry_lines(&g), g.skipped), (vec!["z@1.0.0:3".into()], 1));
    }
}

#[test]
fn an_edge_to_a_skipped_package_does_not_go_to_another_one() {
    let good = package("a", "1.0.0", INDEX, &[]);
    let broken = "[[package]]\nname = \"a\"\nversion = 2\n\n\n\n".to_string();
    let (edges, _, g) = refer("a", &[good, broken]);
    assert_eq!(edges.len(), 0);
    assert_eq!(reasons(&g), both(LockReason::LinesSkipped));
}

#[test]
fn an_edge_to_the_only_package_of_a_name_leads_nowhere_if_that_was_skipped() {
    let good = package("good", "1.0.0", INDEX, &[]);
    let broken = package("a", "1.0.0", "unknown", &[]);
    for reference in ["a", "a 1.0.0", "a 1.0.0 (unknown)"] {
        let (edges, dangling, g) = refer(reference, &[good.clone(), broken.clone()]);
        assert_eq!((edges.len(), dangling), (0, 0), "{reference}");
        assert_eq!(reasons(&g), both(LockReason::LinesSkipped), "{reference}");
    }
}

#[test]
fn a_broken_reference_costs_edges_only() {
    let a = package("a", "1.0.0", INDEX, &[]);
    for deps in [
        "7",
        "\"a\"",
        "[7]",
        "[\"a 1.0.0 registry\"]",
        "[\"a 1.0.0 (x\"]",
    ] {
        let g = read_text(&format!(
            "{}[[package]]\nname = \"shop\"\nversion = \"0.1.0\"\ndependencies = {deps}\n",
            v3(std::slice::from_ref(&a))
        ));
        assert_eq!(reasons(&g), edges_only(LockReason::LinesSkipped), "{deps}");
        assert_eq!((g.entries.len(), g.skipped), (2, 1), "{deps}");
    }
}

#[test]
fn a_package_or_key_given_twice_is_not_read() {
    // Cargo refuses both.
    let a = package("a", "1.0.0", INDEX, &[]);
    let g = read_text(&v3(&[a.clone(), a.clone()]));
    assert_eq!(reasons(&g), both(LockReason::ParseError));
    for again in [
        "dependencies = [\"b\"]",
        "\"dependencies\" = [\"b\"]",
        "'depend\u{65}ncies' = []",
        "\"d\\u0065pendencies\" = []",
        "name = \"b\"",
    ] {
        let g = read_text(&format!("{}{again}\n", v3(std::slice::from_ref(&a))));
        assert_eq!(reasons(&g), both(LockReason::ParseError), "{again}");
    }
}

#[test]
fn signs_inside_strings_and_comments_are_no_keys() {
    let g = read_text(&format!(
        "# a = b \"\n{V3}\n[metadata]\n\"x = y\" = 'z = \"'\nm = \"\"\"\nq = \"r\" \\\" = \"\"\" # = '\nn = '''\n' = \n'''\ne = \"\\\\\"\nl = [ \"=\", # =\n '=' ]\n"
    ));
    assert_eq!((g.entries.len(), reasons(&g)), (4, READ));
}

#[test]
fn a_cut_file_reads_only_when_cut_after_a_line() {
    // The format has no closing mark, so a cut between two lines can leave
    // a valid file. What is read then is a start of the whole: only the
    // last entry can lack something.
    for text in [V1, V2, V3, V4] {
        let whole = read_text(text);
        let mut read = 0;
        for end in 0..text.len() {
            let g = read_text(&text[..end]);
            if reasons(&g) != READ {
                continue;
            }
            assert!(text[..end].ends_with('\n'), "cut at {end}");
            let before_last = g.entries.len() - 1;
            assert_eq!(
                g.entries[..before_last],
                whole.entries[..before_last],
                "cut at {end}"
            );
            read += 1;
        }
        assert!(read > 0);
    }
}

#[test]
fn a_cut_that_loses_a_package_something_refers_to_is_partial() {
    let at = V3.find("[[package]]\nname = \"twin_set\"").unwrap();
    let g = read_text(&V3[..at]);
    assert_eq!((g.entries.len(), g.dangling), (3, 1));
    assert_eq!(reasons(&g), both(LockReason::Dangling));
}

#[test]
fn a_header_that_cargo_does_not_write_is_not_read() {
    for header in [
        format!("[{}]", "a".repeat(1_000)),
        format!("  [['{}']]", "a".repeat(1_000)),
    ] {
        let g = read_text(&format!("{V3}\n{header}\nx = 1\n"));
        assert_eq!(reasons(&g), both(LockReason::ParseError));
    }
}

#[test]
fn a_control_character_is_not_read() {
    // TOML forbids them. A line break that our TOML reader does not see as
    // one, in a comment, would hide the package after it.
    let hidden = format!("{V3}# x\r[[package]]\rname = \"lost\"\rversion = \"1.0.0\"\n");
    let g = read_text(&hidden);
    assert_eq!(reasons(&g), both(LockReason::ParseError));
    for c in ['\0', '\u{1}', '\u{b}', '\u{c}', '\u{1f}', '\u{7f}', '\r'] {
        let g = read_text(&format!("{V3}# a{c}b\n"));
        assert_eq!(reasons(&g), both(LockReason::ParseError), "{c:?}");
    }
    // Tabs and the line breaks of Windows are no such thing.
    let g = read_text(&format!("{V3}# a\tb\n").replace('\n', "\r\n"));
    assert_eq!((reasons(&g), g.entries.len()), (READ, 4));
}

#[test]
fn a_table_that_cargo_does_not_have_is_not_read() {
    for header in ["[[pakage]]", "[package]", "[[root]]", "[patch]", "[x.y]"] {
        let g = read_text(&format!(
            "{V3}\n{header}\nname = \"lost\"\nversion = \"1.0.0\"\n"
        ));
        assert_eq!(reasons(&g), both(LockReason::ParseError), "{header}");
    }
    for header in ["[metadata]", "[[patch.unused]]", "[[patch.unused]] # [x]"] {
        let g = read_text(&format!("{V3}\n{header}\nname = \"x\"\n"));
        assert_eq!((reasons(&g), g.entries.len()), (READ, 4), "{header}");
    }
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
fn text_that_is_not_toml_is_not_read() {
    let conflict = V3.replace(
        "\n[[package]]\nname = \"shop\"",
        "\n<<<<<<< ours\n[[package]]\nname = \"shop\"",
    );
    assert_ne!(conflict, V3);
    for text in [conflict.as_str(), "version = \n", "[[package\n", "{}"] {
        assert_eq!(reasons(&read_text(text)), both(LockReason::ParseError));
    }
    let g = read(
        b"version = 3 # \xff\n",
        &Limits::DEFAULT,
        &LockCaps::DEFAULT,
    );
    assert_eq!(reasons(&g), both(LockReason::NotUtf8));
}

// ---------------------------------------------------------- hostile files

#[test]
fn nesting_is_capped() {
    let nested = |levels: usize| {
        read_text(&format!(
            "{V3}\n[metadata]\nx = {}{}\n",
            "[".repeat(levels),
            "]".repeat(levels)
        ))
    };
    assert_eq!(reasons(&nested(63)), READ);
    assert_eq!(reasons(&nested(100)), both(LockReason::DepthCap));
    assert_eq!(reasons(&nested(2_000_000)), both(LockReason::DepthCap));
}

#[test]
fn too_many_entries_leave_none() {
    let caps = LockCaps {
        entries: 3,
        ..LockCaps::DEFAULT
    };
    let g = read(V3.as_bytes(), &Limits::DEFAULT, &caps);
    assert_eq!(
        (g.entries.len(), reasons(&g)),
        (0, both(LockReason::EntryCap))
    );
    let g = read(V1.as_bytes(), &Limits::DEFAULT, &caps);
    assert_eq!((g.entries.len(), reasons(&g)), (3, READ));
}

#[test]
fn too_many_edges_leave_the_entries_and_what_they_lack() {
    let caps = LockCaps {
        edges: 2,
        ..LockCaps::DEFAULT
    };
    let g = read(V2.as_bytes(), &Limits::DEFAULT, &caps);
    assert_eq!((g.edges.len(), reasons(&g)), (1, READ));
    let g = read(V3.as_bytes(), &Limits::DEFAULT, &caps);
    assert_eq!((g.entries.len(), g.edges.len()), (4, 0));
    assert_eq!(reasons(&g), edges_only(LockReason::EdgeCap));
    // A package that is missing is noticed past the cap too.
    let lacking = V3.replace(" \"leaf 2.0.0\",\n", " \"leaf 2.0.0\",\n \"zero\",\n");
    let g = read(lacking.as_bytes(), &Limits::DEFAULT, &caps);
    assert_eq!(
        reasons(&g),
        (Some(LockReason::Dangling), Some(LockReason::EdgeCap))
    );
}

#[test]
fn an_edge_with_too_many_candidates_is_dangling() {
    let many = |n: usize| -> Vec<String> {
        (0..n)
            .map(|i| package("a", "1.0.0", &format!("registry+https://r{i}.example"), &[]))
            .collect()
    };
    let reference = "a 1.0.0 (registry+https://r1.example)";
    let (edges, dangling, _) = refer(reference, &many(64));
    assert_eq!((edges.len(), dangling), (1, 0));
    let (edges, dangling, g) = refer(reference, &many(65));
    assert_eq!((edges.len(), dangling), (0, 1));
    assert_eq!(reasons(&g), edges_only(LockReason::Dangling));
}

#[test]
fn cycles_are_legal() {
    let g = read_text(&v3(&[
        package("a", "1.0.0", INDEX, &["a", "b"]),
        package("b", "1.0.0", INDEX, &["a"]),
    ]));
    assert_eq!((g.edges.len(), reasons(&g)), (3, READ));
}
