//! Tests of the join of `package.json` files and npm lockfiles: one per
//! rule.

use super::*;
use crate::facts::locks::tests::{Joined, join};

const STALE: &str = "partial stale_lockfile";
const NO_ENTRY: &str = "not_read stale_lockfile";
const NOT_COMPARED: &str = "partial declaration_not_compared";

/// A version 3 file with these members of `packages`.
fn v3(packages: &[&str]) -> String {
    format!(
        "{{\"lockfileVersion\":3,\"packages\":{{{}}}}}",
        packages.join(",")
    )
}

/// A version 1 file with these members of `dependencies`.
fn v1(dependencies: &[&str]) -> String {
    format!(
        "{{\"lockfileVersion\":1,\"requires\":true,\"dependencies\":{{{}}}}}",
        dependencies.join(",")
    )
}

fn pair(manifest: &str, lock: &str) -> Joined {
    join(&[("package.json", manifest), ("package-lock.json", lock)])
}

/// The project itself, with these declarations and nothing else.
fn project(declared: Vec<Declared<'_>>) -> Manifest<'_> {
    Manifest {
        module: ModuleIdx(0),
        package: Package {
            dir: String::new(),
            name: None,
            version: None,
            in_full: true,
            declared,
        },
        in_force: true,
    }
}

fn alone(file: &SourceFile, project: Manifest<'_>, caps: &LockCaps) -> LockOccurrence {
    let rest = Rest {
        overrides: &[],
        members_known: true,
    };
    occurrence(file, &[project], rest, |_| None, &Limits::DEFAULT, caps)
}

/// The state of a `package.json` with these fields beside a version 3 file
/// whose own entry has `own`, and which has `a` 1.2.0 installed.
fn state_v3(manifest: &str, own: &str) -> String {
    let own_entry = format!(r#""":{own}"#);
    let mut packages = vec![
        &own_entry[..],
        r#""node_modules/a":{"version":"1.2.0"}"#,
        r#""node_modules/alias":{"name":"real","version":"1.2.0"}"#,
        r#""node_modules/git":{"version":"1.2.0","resolved":"git+ssh://git@host.example/o/git.git#0123"}"#,
    ];
    if own.contains("member") {
        packages.push(r#""node_modules/member":{"resolved":"packages/member","link":true}"#);
        packages.push(r#""packages/member":{"version":"1.2.0"}"#);
    }
    join(&[
        ("package.json", manifest),
        ("package-lock.json", &v3(&packages)),
        (
            "packages/member/package.json",
            r#"{"name":"member","version":"1.2.0"}"#,
        ),
    ])
    .state("package.json")
}

/// The same for a version 1 file with this one dependency.
fn state_v1(manifest: &str, dependency: &str) -> String {
    pair(manifest, &v1(&[dependency])).state("package.json")
}

/// Many packages can ask for one member. Its version, which can be a long
/// text, is parsed once, and compared once with each range.
#[test]
fn a_member_is_compared_once_with_each_range() {
    use crate::facts::locks::join::COMPARED;
    let mut files = vec![
        (
            "package.json".to_string(),
            r#"{"workspaces":["p/*"]}"#.to_string(),
        ),
        (
            "p/m/package.json".to_string(),
            r#"{"name":"m","version":"1.5.0"}"#.to_string(),
        ),
    ];
    let mut packages = vec![
        r#""":{}"#.to_string(),
        r#""node_modules/m":{"resolved":"p/m","link":true}"#.to_string(),
        r#""p/m":{"version":"1.4.0"}"#.to_string(),
    ];
    for i in 0..40 {
        let own = format!(r#"{{"dependencies":{{"m":"^1.{}"}}}}"#, i % 2);
        packages.push(format!(r#""p/x{i}":{own}"#));
        files.push((format!("p/x{i}/package.json"), own));
    }
    let packages: Vec<&str> = packages.iter().map(String::as_str).collect();
    files.push(("package-lock.json".to_string(), v3(&packages)));
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    COMPARED.set(0);
    let got = join(&files);
    assert_eq!(COMPARED.get(), 2);
    assert_eq!(got.state("p/x7/package.json"), "read");
}

// ------------------------------------------------------ versions 2 and 3

#[test]
fn a_healthy_workspace_is_read_and_starts_at_its_own_entries() {
    let lock = include_str!("../../fixtures/npm-v3.json");
    let got = join(&[
        (
            "package.json",
            r#"{"name":"shop","workspaces":["packages/*"],
                "dependencies":{"left":"^1.0.0","right":"^1.0.0","cart":"*"},
                "devDependencies":{"lint":"^5.0.0"}}"#,
        ),
        (
            "packages/cart/package.json",
            r#"{"name":"cart","dependencies":{"leaf":"^1.0.0"}}"#,
        ),
        ("package-lock.json", lock),
    ]);
    for (manifest, start) in [
        ("package.json", "shop@1.0.0 Own"),
        ("packages/cart/package.json", "@0.1.0 Own"),
    ] {
        assert_eq!(got.lockfile(manifest), "package-lock.json");
        assert_eq!(got.state(manifest), "read", "{manifest}");
        assert_eq!(got.starts(manifest), [start]);
    }
    assert_eq!(got.0.locks.len(), 1);
}

#[test]
fn a_module_without_an_entry_is_not_read() {
    let got = join(&[
        (
            "package.json",
            r#"{"workspaces":["packages/*"],"dependencies":{"a":"1"}}"#,
        ),
        ("packages/new/package.json", r#"{"dependencies":{"b":"1"}}"#),
        ("packages/empty/package.json", r#"{"name":"empty"}"#),
        (
            "package-lock.json",
            &v3(&[
                r#""":{"dependencies":{"a":"1"}}"#,
                r#""node_modules/a":{"version":"1.2.0"}"#,
            ]),
        ),
    ]);
    // The new one can move what the others get.
    assert_eq!(got.state("package.json"), STALE);
    assert_eq!(got.state("packages/new/package.json"), NO_ENTRY);
    assert!(got.starts("packages/new/package.json").is_empty());
    // One that declares nothing needs nothing.
    assert_eq!(got.state("packages/empty/package.json"), "read");
}

#[test]
fn a_new_declaration_is_stale() {
    for section in [
        "dependencies",
        "devDependencies",
        "optionalDependencies",
        "peerDependencies",
    ] {
        let listed = format!(r#"{{"{section}":{{"a":"^1.0.0"}}}}"#);
        assert_eq!(state_v3(&listed, &listed), "read", "{section}");
        assert_eq!(state_v3(&listed, "{}"), STALE, "{section}");
        // Listed in another section does not count.
        let other = r#"{"dependencies":{"b":"1"},"bundleDependencies":["a"]}"#;
        assert_eq!(state_v3(&listed, other), STALE, "{section}");
    }
}

#[test]
fn a_range_that_moved_is_stale_unless_the_locked_version_fits() {
    let own = r#"{"dependencies":{"a":"^1.0.0"}}"#;
    for (range, state) in [
        ("^1.2.0", "read"),
        ("", "read"),
        ("*", "read"),
        ("1 || 2", "read"),
        ("^1.3.0", STALE),
        ("^2.0.0", STALE),
        ("latest", STALE),
        ("git+ssh://git@host.example/o/a.git", STALE),
        ("file:../a", STALE),
        ("npm:other@^1.0.0", STALE),
    ] {
        let manifest = format!(r#"{{"dependencies":{{"a":"{range}"}}}}"#);
        assert_eq!(state_v3(&manifest, own), state, "{range}");
    }
}

#[test]
fn a_source_that_changed_is_stale() {
    let git = r#"{"dependencies":{"git":"git+ssh://git@host.example/o/git.git"}}"#;
    assert_eq!(state_v3(git, git), "read");
    let registry = r#"{"dependencies":{"git":"^1.0.0"}}"#;
    assert_eq!(state_v3(registry, git), STALE);
    // An alias that now stands for another package, or for none.
    let alias = |spec: &str| format!(r#"{{"dependencies":{{"alias":"{spec}"}}}}"#);
    let own = alias("npm:real@^1.0.0");
    for (spec, state) in [
        ("npm:real@^1.0.0", "read"),
        ("npm:real@^1.1.0", "read"),
        ("npm:real@^2.0.0", STALE),
        ("npm:other@^1.0.0", STALE),
        ("^1.0.0", STALE),
    ] {
        assert_eq!(state_v3(&alias(spec), &own), state, "{spec}");
    }
}

/// The state of a root, or of its member `app`, that declares its member `b`
/// as `declared`. The lockfile has the text `locked` and `b` at 1.0.0;
/// `b`'s own `package.json` now has the fields `b`.
fn on_a_member(by_root: bool, locked: &str, declared: &str, b: &str) -> String {
    let of = |spec: &str| format!(r#""dependencies":{{"b":"{spec}"}}"#);
    let (root, app) = if by_root {
        (declared, "*")
    } else {
        ("*", declared)
    };
    let (locked_root, locked_app) = if by_root {
        (locked, "*")
    } else {
        ("*", locked)
    };
    let mut files = vec![
        (
            "package.json",
            format!(r#"{{"workspaces":["p/*"],{}}}"#, of(root)),
        ),
        (
            "p/app/package.json",
            format!(r#"{{"name":"app",{}}}"#, of(app)),
        ),
        (
            "package-lock.json",
            v3(&[
                &format!(r#""":{{"workspaces":["p/*"],{}}}"#, of(locked_root)),
                &format!(r#""p/app":{{"version":"1.0.0",{}}}"#, of(locked_app)),
                r#""p/b":{"version":"1.0.0"}"#,
                r#""node_modules/app":{"resolved":"p/app","link":true}"#,
                r#""node_modules/b":{"resolved":"p/b","link":true}"#,
            ]),
        ),
    ];
    if !b.is_empty() {
        files.push(("p/b/package.json", format!("{{{b}}}")));
    }
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
    join(&files).state(if by_root {
        "package.json"
    } else {
        "p/app/package.json"
    })
}

const B1: &str = r#""name":"b","version":"1.0.0""#;

#[test]
fn a_member_is_checked_against_its_own_manifest() {
    let b2 = r#""name":"b","version":"2.0.0""#;
    let pre = r#""name":"b","version":"2.0.0-rc.1""#;
    for (locked, declared, b, state) in [
        ("^1.0.0", "^1.0.0", B1, "read"),
        ("^1.0.0", "*", B1, "read"),
        ("^1.0.0", "1.x", B1, "read"),
        ("^1.0.0", "^2.0.0", B1, STALE),
        // A release that raises a member together with its users. The
        // lockfile still has the old version.
        ("^1.0.0", "^2.0.0", b2, "read"),
        // One that forgets them: npm then takes `b` 1 from the registry.
        ("^1.0.0", "^1.0.0", b2, STALE),
        ("*", "*", b2, "read"),
        ("^1.0.0", "^2.0.0", pre, STALE),
        // Nothing has moved, whatever made npm take it.
        ("^9.0.0", "^9.0.0", B1, "read"),
        ("latest", "latest", B1, "read"),
        ("latest", "latest", b2, "read"),
        ("^1.0.0", "latest", B1, STALE),
        // No version is stated.
        ("^1.0.0", "*", r#""name":"b""#, "read"),
        ("^1.0.0", "^1.1.0", r#""name":"b""#, NOT_COMPARED),
    ] {
        assert_eq!(
            on_a_member(false, locked, declared, b),
            state,
            "{locked} to {declared} with {b}"
        );
    }
}

#[test]
fn a_member_under_an_alias_is_compared_by_name() {
    for (declared, state) in [
        ("npm:b@^1.0.0", "read"),
        ("npm:b@^2.0.0", STALE),
        ("npm:lodash@^1.0.0", STALE),
        ("npm:lodash@^4.0.0", STALE),
    ] {
        assert_eq!(
            on_a_member(false, "^1.0.0", declared, B1),
            state,
            "{declared}"
        );
    }
    // The name in its own manifest counts.
    let renamed = r#""name":"c","version":"1.0.0""#;
    assert_eq!(on_a_member(false, "^1.0.0", "^1.0.0", renamed), STALE);
    assert_eq!(on_a_member(true, "^1.0.0", "^1.0.0", renamed), STALE);
    let nameless = r#""version":"1.0.0""#;
    assert_eq!(on_a_member(false, "^1.0.0", "1", nameless), "read");
}

#[test]
fn the_root_takes_its_members_whatever_it_asks_for() {
    for declared in ["^1.0.0", "^2.0.0", "latest", "npm:lodash@^4.0.0"] {
        assert_eq!(
            on_a_member(true, "^1.0.0", declared, B1),
            "read",
            "{declared}"
        );
    }
}

#[test]
fn a_member_whose_manifest_is_not_there_is_not_compared() {
    for by_root in [false, true] {
        assert_eq!(on_a_member(by_root, "^1.0.0", "^1.0.0", ""), NOT_COMPARED);
        assert_eq!(on_a_member(by_root, "^1.0.0", "^1.1.0", ""), NOT_COMPARED);
    }
}

#[test]
fn a_folder_asked_for_by_path_is_not_checked_against_a_range() {
    let path = r#"{"dependencies":{"member":"file:packages/member"}}"#;
    assert_eq!(state_v3(path, path), "read");
    let moved = r#"{"dependencies":{"member":"^2.0.0"}}"#;
    assert_eq!(state_v3(moved, path), STALE);
}

#[test]
fn an_optional_dependency_counts_once() {
    // npm lists it as optional only, also when the manifest has it twice.
    let manifest = r#"{"dependencies":{"a":"^1.0.0"},"optionalDependencies":{"a":"^1.0.0"}}"#;
    let own = r#"{"optionalDependencies":{"a":"^1.0.0"}}"#;
    assert_eq!(state_v3(manifest, own), "read");
}

#[test]
fn a_package_can_be_a_peer_and_a_dev_dependency() {
    let both = r#"{"peerDependencies":{"a":">=1"},"devDependencies":{"a":"^1.2.0"}}"#;
    assert_eq!(state_v3(both, both), "read");
    let moved = r#"{"peerDependencies":{"a":">=1"},"devDependencies":{"a":"^2.0.0"}}"#;
    assert_eq!(state_v3(moved, both), STALE);
    // npm goes by the dev dependency then.
    let peer = r#"{"peerDependencies":{"a":">=9"},"devDependencies":{"a":"^1.2.0"}}"#;
    assert_eq!(state_v3(peer, both), "read");
    assert_eq!(state_v3(peer, peer), "read");
    let alone = r#"{"peerDependencies":{"a":">=9"}}"#;
    assert_eq!(state_v3(alone, alone), NOT_COMPARED);
}

#[test]
fn a_declaration_that_leads_to_no_entry_is_stale() {
    for (section, state) in [
        ("dependencies", STALE),
        ("devDependencies", STALE),
        ("optionalDependencies", STALE),
        // A peer need not be installed.
        ("peerDependencies", "read"),
    ] {
        let listed = format!(r#"{{"{section}":{{"gone":"^1.0.0"}}}}"#);
        assert_eq!(state_v3(&listed, &listed), state, "{section}");
    }
    // Without the package nothing says whether the new range is met.
    assert_eq!(
        state_v3(
            r#"{"peerDependencies":{"gone":"^2.0.0"}}"#,
            r#"{"peerDependencies":{"gone":"^1.0.0"}}"#
        ),
        STALE
    );
}

#[test]
fn a_peer_that_is_no_longer_optional_has_to_be_installed() {
    let peer = |meta: &str| format!(r#"{{"peerDependencies":{{"gone":"^1.0.0"}}{meta}}}"#);
    let optional = peer(r#","peerDependenciesMeta":{"gone":{"optional":true}}"#);
    let not = peer(r#","peerDependenciesMeta":{"gone":{"optional":false}}"#);
    let plain = peer("");
    for (manifest, own, state) in [
        (&optional, &optional, "read"),
        (&plain, &optional, STALE),
        (&not, &optional, STALE),
        (&optional, &plain, "read"),
        // npm was told not to install peers.
        (&plain, &plain, "read"),
    ] {
        assert_eq!(state_v3(manifest, own), state, "{own} to {manifest}");
    }
    // One that is installed and now optional can be left out.
    let [plain, optional] = [plain, optional].map(|m| m.replace("gone", "a"));
    assert_eq!(state_v3(&plain, &optional), "read");
    assert_eq!(state_v3(&optional, &optional), "read");
    assert_eq!(state_v3(&optional, &plain), STALE);
}

// -------------------------------------------------------------- version 1

#[test]
fn a_version_1_file_starts_at_the_direct_dependencies() {
    let got = pair(
        r#"{"dependencies":{"left":"^1.0.0"},"devDependencies":{"lint":"~5.0.0"},
            "optionalDependencies":{"twin":"2.x"}}"#,
        include_str!("../../fixtures/npm-v1.json"),
    );
    assert_eq!(got.state("package.json"), "read");
    assert_eq!(
        got.starts("package.json"),
        [
            "left@1.2.0 Direct(Normal)",
            "lint@5.0.0 Direct(Dev)",
            "twin@2.0.0 Direct(Optional)",
        ]
    );
}

#[test]
fn a_dependency_that_a_version_1_file_lacks_is_stale() {
    let a = r#""a":{"version":"1.2.0","dependencies":{"b":{"version":"1.0.0"}}}"#;
    for section in ["dependencies", "devDependencies", "optionalDependencies"] {
        // `b` is only installed inside `a`.
        let manifest = format!(r#"{{"{section}":{{"a":"1","b":"1"}}}}"#);
        assert_eq!(state_v1(&manifest, a), STALE, "{section}");
    }
}

#[test]
fn a_version_1_file_without_dependencies_goes_with_a_module_that_has_none() {
    let lock = r#"{"name":"x","version":"1.0.0","lockfileVersion":1}"#;
    let state = |manifest: &str| pair(manifest, lock).state("package.json");
    assert_eq!(state(r#"{"name":"x"}"#), "read");
    assert_eq!(state(r#"{"dependencies":{"a":"1"}}"#), STALE);
    // Some versions of npm install a peer, others do not.
    assert_eq!(state(r#"{"peerDependencies":{"a":"1"}}"#), NOT_COMPARED);
    let optional = r#"{"peerDependencies":{"a":"1"},
        "peerDependenciesMeta":{"a":{"optional":true}}}"#;
    assert_eq!(state(optional), "read");
}

#[test]
fn a_version_1_range_that_moved_is_stale() {
    for (version, range, state) in [
        ("1.2.0", "^1.0.0", "read"),
        ("1.2.0", "", "read"),
        ("1.2.0", "^2.0.0", STALE),
        ("1.2.0", "<1", STALE),
        // An operator before a wildcard.
        ("2.1.0", "<2.x", STALE),
        ("1.5.0", ">1.x", STALE),
        ("1.2.5", "<1.2.x", STALE),
        ("1.0.0", ">*", STALE),
        ("1.0.0", "<x", STALE),
        ("2.5.0", ">=1.x", "read"),
        ("1.9.0", "^1.2.x", "read"),
        // A pre-release is only in a range that names one.
        ("2.0.0-rc.1", "^1.0.0", STALE),
        ("2.0.0-rc.1", "^2.0.0-rc.0", "read"),
        ("2.0.0-rc.1", "*", "read"),
        ("1.2.0-rc.1", ">=1.0.0 <11.2.0-rc.0", STALE),
        // One that another alternative names does not count.
        ("2.0.0-rc.0", "^1 || ^2.0.0-rc.1", STALE),
        ("2.0.0-rc.0", ">=1 || ^2.0.0-rc.1", STALE),
        ("2.0.0-rc.2", "^1 || ^2.0.0-rc.1", "read"),
        ("1.0.0-rc10", ">=1.0.0-rc2", NOT_COMPARED),
        ("1.0.0-RC.1", ">=1.0.0-beta.1", NOT_COMPARED),
        ("1.0.0-rc.1", ">=1.0.0-beta.2 <2", "read"),
        ("npm:real@1.2.0", "npm:real@^1.0.0", "read"),
        ("npm:real@1.2.0", "npm:real", "read"),
        ("npm:real@1.2.0", "npm:real@^2.0.0", STALE),
        ("npm:real@1.2.0", "npm:other@^1.0.0", STALE),
        ("npm:real@1.2.0", "^1.0.0", STALE),
        ("1.2.0", "npm:real@^1.0.0", STALE),
    ] {
        assert_eq!(
            state_v1(
                &format!(r#"{{"dependencies":{{"a":"{range}"}}}}"#),
                &format!(r#""a":{{"version":"{version}"}}"#)
            ),
            state,
            "{version} for {range}"
        );
    }
}

#[test]
fn a_version_1_address_is_compared_with_the_one_locked() {
    let git = r#""version":"git+ssh://git@github.com/o/a.git#0123""#;
    let hosted = r#""version":"github:o/a#0123""#;
    let url = r#""version":"https://host.example/a.tgz""#;
    let path = r#""version":"file:../a""#;
    let registry = r#""version":"1.0.0""#;
    for (spec, entry, state) in [
        ("https://host.example/a.tgz", url.to_string(), "read"),
        ("https://host.example/b.tgz", url.to_string(), STALE),
        ("https://host.example/a.tgz", registry.to_string(), STALE),
        ("^1.0.0", url.to_string(), STALE),
        // The file does not repeat what the folder declares.
        ("file:../a", path.to_string(), NOT_COMPARED),
        ("../a", path.to_string(), NOT_COMPARED),
        ("file:.././a/", path.to_string(), NOT_COMPARED),
        ("file:../b", path.to_string(), STALE),
        ("file:/v/a", r#""version":"file:/v/a""#.into(), NOT_COMPARED),
        ("file:/v/a", r#""version":"file:v/a""#.into(), STALE),
        ("file:v/a", r#""version":"file:/v/a""#.into(), STALE),
        ("file:///v/a", r#""version":"file:/v/a""#.into(), NOT_COMPARED),
        ("file:../a", registry.to_string(), STALE),
        ("^1.0.0", path.to_string(), STALE),
        (
            "git+ssh://git@github.com/o/a.git#v1",
            format!(r#"{git},"from":"git+ssh://git@github.com/o/a.git#v1""#),
            "read",
        ),
        (
            "git+ssh://git@github.com/o/a.git#v1",
            format!(r#"{git},"from":"a@git+ssh://git@github.com/o/a.git#v1""#),
            "read",
        ),
        (
            "git+ssh://git@github.com/o/a.git#v2",
            format!(r#"{git},"from":"git+ssh://git@github.com/o/a.git#v1""#),
            STALE,
        ),
        (
            "git+ssh://git@github.com/o/b.git#v1",
            format!(r#"{git},"from":"git+ssh://git@github.com/o/a.git#v1""#),
            STALE,
        ),
        // npm writes the short form out.
        ("o/a#v1", format!(r#"{hosted},"from":"github:o/a#v1""#), "read"),
        ("o/a#v2", format!(r#"{hosted},"from":"github:o/a#v1""#), STALE),
        ("o/a", format!(r#"{hosted},"from":"github:o/a#v1""#), STALE),
        // The port is part of the address.
        (
            "git+https://host.example:1/o/a.git",
            r#""version":"git+https://host.example:2/o/a.git#0","from":"git+https://host.example:2/o/a.git""#.into(),
            STALE,
        ),
        ("git+ssh://git@github.com/o/a.git#v1", git.to_string(), NOT_COMPARED),
        ("git+ssh://git@github.com/o/a.git", registry.to_string(), STALE),
        ("^1.0.0", git.to_string(), STALE),
        ("latest", registry.to_string(), NOT_COMPARED),
        ("npm:a@next", registry.to_string(), NOT_COMPARED),
        ("latest", git.to_string(), STALE),
        ("workspace:*", registry.to_string(), NOT_COMPARED),
    ] {
        assert_eq!(
            state_v1(
                &format!(r#"{{"dependencies":{{"a":"{spec}"}}}}"#),
                &format!(r#""a":{{{entry}}}"#)
            ),
            state,
            "{spec} with {entry}"
        );
    }
}

#[test]
fn a_version_1_file_says_nothing_of_a_module_in_another_folder() {
    let got = join(&[
        (
            "package.json",
            r#"{"workspaces":["p/*"],"dependencies":{"a":"1"}}"#,
        ),
        ("p/x/package.json", r#"{"dependencies":{"a":"1"}}"#),
        ("package-lock.json", &v1(&[r#""a":{"version":"1.2.0"}"#])),
    ]);
    assert_eq!(got.state("package.json"), NOT_COMPARED);
    assert_eq!(got.state("p/x/package.json"), STALE);
    assert!(got.starts("p/x/package.json").is_empty());
}

// ------------------------------------------------- which lockfile, and gaps

#[test]
fn every_lockfile_has_an_occurrence() {
    let manifest = r#"{"dependencies":{"a":"1"}}"#;
    let npm = v3(&[
        r#""":{"dependencies":{"a":"1"}}"#,
        r#""node_modules/a":{"version":"1.2.0"}"#,
    ]);
    let got = join(&[
        ("both/package.json", manifest),
        ("both/package-lock.json", &npm),
        ("both/npm-shrinkwrap.json", &npm),
        ("orphan/package-lock.json", &npm),
        ("yarn/package.json", manifest),
        ("yarn/yarn.lock", "a@1:\n  version \"1.2.0\"\n"),
        ("pnpm/package.json", manifest),
        ("pnpm/pnpm-lock.yaml", "lockfileVersion: '9.0'\n"),
        (
            "bun/package.json",
            r#"{"packageManager":"bun@1.2.0","dependencies":{"a":"1"}}"#,
        ),
        ("bun/package-lock.json", &npm),
        ("alone/package.json", manifest),
    ]);
    let mut paths: Vec<_> = got
        .0
        .locks
        .iter()
        .map(|l| (l.path.as_str(), l.status.entries_state().as_str()))
        .collect();
    paths.sort_unstable();
    assert_eq!(
        paths,
        [
            ("both/npm-shrinkwrap.json", "read"),
            ("both/package-lock.json", "read"),
            ("bun/package-lock.json", "read"),
            ("orphan/package-lock.json", "read"),
            ("pnpm/pnpm-lock.yaml", "not_read"),
            ("yarn/yarn.lock", "not_read"),
        ]
    );
    for (manifest, lockfile, state) in [
        ("both/package.json", "both/npm-shrinkwrap.json", "read"),
        ("yarn/package.json", "yarn/yarn.lock", "not_read"),
        ("pnpm/package.json", "pnpm/pnpm-lock.yaml", "not_read"),
        ("bun/package.json", "none", "none"),
        ("alone/package.json", "none", "none"),
    ] {
        assert_eq!(got.lockfile(manifest), lockfile);
        assert_eq!(got.state(manifest), state, "{manifest}");
    }
}

#[test]
fn a_lockfile_of_a_tool_that_is_not_used_is_not_in_force() {
    let npm = v3(&[
        r#""":{"dependencies":{"a":"1"}}"#,
        r#""node_modules/a":{"version":"1.2.0"}"#,
    ]);
    for (tool, lockfile, state) in [
        ("npm@11.0.0", "package-lock.json", "read"),
        ("yarn@4.1.0", "none", "none"),
        ("pnpm@10.0.0+sha512.0123", "none", "none"),
        ("other@1.0.0", "none", "none"),
        ("yarn", "none", "none"),
    ] {
        let manifest = format!(r#"{{"packageManager":"{tool}","dependencies":{{"a":"1"}}}}"#);
        let got = pair(&manifest, &npm);
        assert_eq!(got.lockfile("package.json"), lockfile, "{tool}");
        assert_eq!(got.state("package.json"), state, "{tool}");
        // It still has what it has.
        assert_eq!(got.0.locks.len(), 1);
    }
    // The root's tool installs its members too.
    let got = join(&[
        (
            "package.json",
            r#"{"packageManager":"yarn@4.1.0","workspaces":["p"]}"#,
        ),
        ("package-lock.json", &npm),
        ("p/package.json", r#"{"dependencies":{"a":"1"}}"#),
    ]);
    assert_eq!(got.lockfile("p/package.json"), "none");
}

/// npm's lockfile is in force only if no file of the project names another
/// tool. The first of `packageManager`, `devEngines` and
/// `pnpm-workspace.yaml` that says anything decides.
#[test]
fn a_tool_can_be_named_in_other_places() {
    let npm = v3(&[
        r#""":{"dependencies":{"a":"1"}}"#,
        r#""node_modules/a":{"version":"1.2.0"}"#,
    ]);
    let pnpm = r#""devEngines":{"packageManager":{"name":"pnpm","version":"10"}},"#;
    let either = r#""devEngines":{"packageManager":[{"name":"pnpm"},{"name":"npm"}]},"#;
    let neither = r#""devEngines":{"packageManager":[{"name":"pnpm"},{"name":"yarn"}]},"#;
    let runtime = r#""devEngines":{"runtime":{"name":"node"}},"#;
    let odd = r#""devEngines":{"packageManager":["pnpm",{"name":7}]},"#;
    let manager = r#""packageManager":"npm@11.0.0","#;
    let both = format!("{manager}{pnpm}");
    for (fields, workspace_file, in_force) in [
        ("", false, true),
        ("", true, false),
        (pnpm, false, false),
        (either, false, true),
        (either, true, true),
        (neither, false, false),
        (runtime, false, true),
        (runtime, true, false),
        (odd, false, true),
        (manager, true, true),
        (&both, false, true),
    ] {
        let manifest = format!(r#"{{{fields}"dependencies":{{"a":"1"}}}}"#);
        let mut files = vec![("package.json", &manifest[..]), ("package-lock.json", &npm)];
        if workspace_file {
            files.push(("pnpm-workspace.yaml", "packages:\n  - p/*\n"));
        }
        let got = join(&files);
        let want = if in_force {
            ("package-lock.json", "read")
        } else {
            ("none", "none")
        };
        let state = got.state("package.json");
        assert_eq!(
            (got.lockfile("package.json"), &state[..]),
            want,
            "{fields} {workspace_file}"
        );
    }
}

#[test]
fn a_member_can_name_its_own_tool() {
    let npm = v1(&[r#""a":{"version":"1.2.0"}"#]);
    let member = |fields: &str| format!(r#"{{{fields}"dependencies":{{"a":"1"}}}}"#);
    let yarn = member(r#""packageManager":"yarn@4.1.0","#);
    let pnpm = member(r#""devEngines":{"packageManager":{"name":"pnpm"}},"#);
    for (root, manifest, in_force) in [
        ("", member(""), true),
        ("", yarn.clone(), false),
        ("", pnpm, false),
        (r#""packageManager":"npm@11.0.0","#, yarn.clone(), false),
        // The root's tool installs its members too.
        (
            r#""packageManager":"yarn@4.1.0","#,
            member(r#""packageManager":"npm@11.0.0","#),
            false,
        ),
    ] {
        let got = join(&[
            ("package.json", &format!(r#"{{{root}"workspaces":["p"]}}"#)),
            ("p/package.json", &manifest),
            ("p/package-lock.json", &npm),
        ]);
        let want = if in_force {
            "p/package-lock.json"
        } else {
            "none"
        };
        assert_eq!(got.lockfile("p/package.json"), want, "{root} {manifest}");
    }
    // The lockfile of the root is the root's to judge.
    let got = join(&[
        ("package.json", r#"{"workspaces":["p"]}"#),
        (
            "package-lock.json",
            &v3(&[
                r#""":{"workspaces":["p"]}"#,
                r#""node_modules/a":{"version":"1.2.0"}"#,
                r#""p":{"dependencies":{"a":"1"}}"#,
            ]),
        ),
        ("p/package.json", &yarn),
    ]);
    assert_eq!(got.lockfile("p/package.json"), "package-lock.json");
    assert_eq!(got.state("p/package.json"), "read");
}

#[test]
fn the_lockfile_of_the_projects_own_tool_is_in_force() {
    let npm = v3(&[
        r#""":{"dependencies":{"a":"1"}}"#,
        r#""node_modules/a":{"version":"1.2.0"}"#,
    ]);
    for (tool, lockfile) in [
        (r#""packageManager":"npm@11.0.0","#, "package-lock.json"),
        ("", "package-lock.json"),
        (r#""packageManager":"yarn@4.1.0","#, "yarn.lock"),
        (r#""packageManager":"pnpm@10.0.0","#, "pnpm-lock.yaml"),
    ] {
        let manifest = format!(r#"{{{tool}"dependencies":{{"a":"1"}}}}"#);
        let got = join(&[
            ("package.json", &manifest),
            ("package-lock.json", &npm),
            ("yarn.lock", "a@1:\n  version \"1.2.0\"\n"),
            ("pnpm-lock.yaml", "lockfileVersion: '9.0'\n"),
        ]);
        assert_eq!(got.lockfile("package.json"), lockfile, "{tool}");
    }
}

#[test]
fn a_member_has_its_own_lockfile_if_the_root_has_none() {
    let got = join(&[
        ("package.json", r#"{"workspaces":["p/*"]}"#),
        ("p/x/package.json", r#"{"dependencies":{"a":"1"}}"#),
        (
            "p/x/package-lock.json",
            &v1(&[r#""a":{"version":"1.2.0"}"#]),
        ),
        ("p/y/package.json", r#"{"dependencies":{"a":"1"}}"#),
    ]);
    assert_eq!(got.lockfile("p/x/package.json"), "p/x/package-lock.json");
    assert_eq!(got.state("p/x/package.json"), "read");
    assert_eq!(got.lockfile("p/y/package.json"), "none");
}

#[test]
fn a_lockfile_that_cannot_be_read_stays_in_force() {
    let got = join(&[
        ("package.json", r#"{"workspaces":["p"]}"#),
        ("package-lock.json", "{"),
        ("p/package.json", r#"{"dependencies":{"a":"1"}}"#),
        ("p/package-lock.json", &v1(&[r#""a":{"version":"1.2.0"}"#])),
    ]);
    assert_eq!(got.lockfile("p/package.json"), "package-lock.json");
    assert_eq!(got.state("p/package.json"), "not_read");
    assert_eq!(got.state("package.json"), "read");
}

#[test]
fn a_manifest_that_was_not_read_in_full_says_so_first() {
    let listed = r#"{"dependencies":{"a":"1"}}"#;
    for manifest in [
        r#"{"dependencies":{"a":"1","b":7}}"#,
        r#"{"dependencies":{"a":"1"},"devDependencies":["b"]}"#,
        r#"{"dependencies":["a"]}"#,
        r#"{"dependencies":{"new":"1"},"devDependencies":7}"#,
    ] {
        assert_eq!(
            state_v3(manifest, listed),
            "partial manifest_not_read",
            "{manifest}"
        );
    }
}

#[test]
fn no_address_is_kept() {
    let spec = "https://user:secret@host.example/secret/a.tgz";
    let git = "git+https://secret@host.example/secret/g.git";
    let manifest = format!(r#"{{"dependencies":{{"a":"{spec}","g":"{git}#v1"}}}}"#);
    let lock = v1(&[
        &format!(r#""a":{{"version":"{spec}"}}"#),
        &format!(r#""g":{{"version":"{git}#0123","from":"{git}#v0"}}"#),
    ]);
    let got = pair(&manifest, &lock);
    assert_eq!(got.state("package.json"), STALE);
    assert!(!format!("{:?}", got.0.locks).contains("secret"));
}

#[test]
fn a_walk_that_was_stopped_compares_nothing() {
    let listed = r#"{"dependencies":{"a":"1"}}"#;
    let lock = v3(&[
        &format!(r#""":{listed}"#),
        r#""node_modules/a":{"version":"1.2.0"}"#,
    ]);
    let nested = v1(&[r#""a":{"version":"1.2.0"}"#]);
    let declared = [Declared {
        kind: EdgeKind::Normal,
        name: "a",
        spec: "1",
        optional_peer: false,
    }];
    for text in [lock, nested] {
        let state = |walk_lookups| {
            let caps = LockCaps {
                walk_lookups,
                ..LockCaps::DEFAULT
            };
            let file = SourceFile {
                path: "package-lock.json".into(),
                blob_oid: "b1".into(),
                kind: crate::parser::FileKind::Lockfile,
                bytes: text.clone().into_bytes(),
            };
            let project = project(declared.to_vec());
            alone(&file, project, &caps).modules[0].state
        };
        assert_eq!(state(9), StartsState::Read, "{text}");
        assert_eq!(
            state(0).reason().map(|r| r.as_str()),
            Some("declaration_not_compared")
        );
    }
}

/// A workspace with these globs, and packages in these folders, each with a
/// lockfile of its own.
fn members(globs: &[String], folders: &[String]) -> Joined {
    let root = format!(r#"{{"name":"root","workspaces":{globs:?}}}"#);
    let mut files = vec![
        ("package.json".to_string(), root),
        ("package-lock.json".to_string(), v3(&[r#""":{}"#])),
    ];
    for f in folders {
        files.push((format!("{f}/package.json"), r#"{"name":"x"}"#.into()));
        files.push((format!("{f}/package-lock.json"), v3(&[r#""":{}"#])));
    }
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (&p[..], &t[..])).collect();
    join(&files)
}

/// Globs of 31 levels, each to be tried at every one of the 60 levels of the
/// packages. None names one.
fn deep_globs(globs: usize, packages: usize) -> (Vec<String>, Vec<String>) {
    let (glob, folder) = ("**/".to_string() + &"a/".repeat(30), "a/".repeat(60));
    let globs = (0..globs).map(|i| format!("{glob}z{i}")).collect();
    let folders = (0..packages).map(|i| format!("{folder}p{i}")).collect();
    (globs, folders)
}

/// The search for the members of a workspace takes a counted number of
/// steps. When they are used up, which lockfile is in force is not known.
#[test]
fn a_search_for_members_that_takes_too_long_is_said() {
    use crate::globs::{MAX_STEPS, STEPS};
    let state_of_last = |globs, packages| {
        let (globs, folders) = deep_globs(globs, packages);
        STEPS.set(0);
        let got = members(&globs, &folders);
        let last = format!("{}/package.json", folders.last().unwrap());
        (got.state(&last), STEPS.get(), got)
    };
    let (state, steps, got) = state_of_last(4, 10);
    assert_eq!(state, "read");
    assert!(steps < 4 * 10 * 4000, "{steps}");
    assert!(got.0.diagnostics.is_empty());
    let (state, steps, got) = state_of_last(256, 100);
    assert_eq!(state, NOT_COMPARED);
    // Each search that is refused is one more step.
    assert!(steps < MAX_STEPS + 1000, "{steps}");
    let said = &got.0.diagnostics;
    assert_eq!(said.len(), 1);
    assert_eq!(said[0].provenance.path, "package.json");
    assert_eq!(got.state("package.json"), "partial manifest_not_read");
}

/// A package that has no lockfile of its own is listed under the one above
/// that can be in force for it.
#[test]
fn a_package_whose_workspace_is_not_known_is_listed_above() {
    let (globs, folders) = deep_globs(256, 100);
    let root = format!(r#"{{"workspaces":{globs:?}}}"#);
    let mut files = vec![
        ("package.json".to_string(), root),
        ("package-lock.json".to_string(), v3(&[r#""":{}"#])),
    ];
    let package = |f: &String| (format!("{f}/package.json"), r#"{"name":"x"}"#.into());
    files.extend(folders.iter().map(package));
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (&p[..], &t[..])).collect();
    let got = join(&files);
    let last = format!("{}/package.json", folders.last().unwrap());
    assert_eq!(got.lockfile(&last), "package-lock.json");
    assert_eq!(got.state(&last), NOT_COMPARED);
}

/// Workspaces in each other: each package is compared with those above it,
/// and the length of its path does not count again for each.
#[test]
fn workspaces_in_each_other_take_one_step_each() {
    let steps = |n: usize| {
        let files: Vec<(String, &str)> = (0..n)
            .map(|i| ("a/".repeat(i) + "package.json", r#"{"workspaces":["z"]}"#))
            .collect();
        let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (&p[..], *t)).collect();
        crate::globs::STEPS.set(0);
        join(&files);
        crate::globs::STEPS.get()
    };
    // One for each file that can name members, one for what of it is not
    // read, and one more for the parent, from which the path is as long as
    // the glob.
    assert_eq!(steps(100), 3 * (100 * 99 / 2) + 99);
}

/// A glob counts however many folders it has.
#[test]
fn a_glob_with_many_levels_names_members() {
    let folder = ["a"; 100].join("/");
    let got = members(&["a/*/".repeat(50)], std::slice::from_ref(&folder));
    let manifest = format!("{folder}/package.json");
    assert_eq!(got.lockfile(&manifest), "package-lock.json");
}

/// The state of the root with these ranges of `a`, whose version is `locked`,
/// under these caps. The lockfile has `other` as the text of each.
fn state_under(version: u32, locked: &str, ranges: &[&str], caps: &LockCaps) -> StartsState {
    let a = format!(r#"{{"version":"{locked}"}}"#);
    let text = match version {
        1 => format!(r#"{{"lockfileVersion":1,"dependencies":{{"a":{a}}}}}"#),
        _ => format!(
            r#"{{"lockfileVersion":3,"packages":{{"":{{"dependencies":{{"a":"other"}}}},"node_modules/a":{a}}}}}"#
        ),
    };
    let file = SourceFile {
        path: "package-lock.json".into(),
        blob_oid: "b1".into(),
        kind: crate::parser::FileKind::Lockfile,
        bytes: text.into_bytes(),
    };
    let declared = |spec| Declared {
        kind: EdgeKind::Normal,
        name: "a",
        spec,
        optional_peer: false,
    };
    let project = project(ranges.iter().map(|r| declared(r)).collect());
    alone(&file, project, caps).modules[0].state
}

/// The comparisons of an npm lockfile are capped as well, in all and in
/// proportion to its declarations and entries.
#[test]
fn the_comparisons_of_a_lockfile_are_capped() {
    use crate::facts::locks::join::NOT_COMPARED;
    let ranges = ["^1.0.0", "^1.1.0", "^1.2.0"];
    for version in [1, 3] {
        let of = |comparisons, candidates| {
            let caps = LockCaps {
                comparisons,
                candidates,
                ..LockCaps::DEFAULT
            };
            state_under(version, "1.2.0", &ranges, &caps)
        };
        assert_eq!(of(3, 64), StartsState::Read);
        assert_eq!(of(2, 64), NOT_COMPARED);
        assert_eq!(of(1000, 0), NOT_COMPARED);
        // One for each declaration would do; there is one for each entry too.
        assert_eq!(of(1000, 1), StartsState::Read);
    }
    // Two entries and one declaration.
    let long = ["^1.0.0    ".repeat(16)];
    let long: Vec<&str> = long.iter().map(String::as_str).collect();
    let caps = |candidates| LockCaps {
        candidates,
        ..LockCaps::DEFAULT
    };
    assert_eq!(1 + (long[0].trim().len() + 5) / 64, 3);
    let state = state_under(3, "1.2.0", &long, &caps(1));
    assert_eq!(state, StartsState::Read);
}

/// A version that is none cannot be compared with a range.
#[test]
fn a_locked_version_that_is_none_is_not_compared() {
    use crate::facts::locks::join::NOT_COMPARED;
    for version in [1, 3] {
        let of = |locked, range| state_under(version, locked, &[range], &LockCaps::DEFAULT);
        assert_eq!(of("one", "^1"), NOT_COMPARED);
        assert_eq!(of("1.0.0", "^1"), StartsState::Read);
        assert_eq!(of("one", "*"), StartsState::Read);
    }
}

// ------------------------------------------- what the other manifests say

/// The project in `app`, which asks for the folder `lib` beside it, locked
/// with these fields of `lib`. That has these fields now.
fn beside(locked: &str, lib: &str) -> String {
    let lock = v3(&[
        r#""":{"dependencies":{"lib":"file:../lib"}}"#,
        &format!(r#""../lib":{{{locked}}}"#),
        r#""node_modules/lib":{"resolved":"../lib","link":true}"#,
    ]);
    let mut files = vec![
        (
            "app/package.json",
            r#"{"dependencies":{"lib":"file:../lib"}}"#,
        ),
        ("app/package-lock.json", &lock[..]),
    ];
    files.extend((!lib.is_empty()).then_some(("lib/package.json", lib)));
    join(&files).state("app/package.json")
}

#[test]
fn a_folder_outside_the_project_has_to_agree() {
    let a = r#""dependencies":{"a":"1"}"#;
    assert_eq!(beside("", r#"{"name":"lib"}"#), "read");
    assert_eq!(beside(a, &format!("{{{a}}}")), "read");
    assert_eq!(beside("", &format!("{{{a}}}")), STALE);
    assert_eq!(beside(a, r#"{"dependencies":{"a":"2"}}"#), STALE);
    assert_eq!(beside(a, "{}"), STALE);
    // It is found by its path, whatever its name.
    assert_eq!(beside("", r#"{"name":"other"}"#), "read");
    assert_eq!(beside("", ""), NOT_COMPARED);
    assert_eq!(beside("", "{"), NOT_COMPARED);
}

/// The state of a project with the folders `one` and `two`. It asks for
/// `one`, and that for `two`, which now has these fields.
fn through(two: &str) -> String {
    let lock = v3(&[
        r#""":{"dependencies":{"one":"file:one"}}"#,
        r#""node_modules/one":{"resolved":"one","link":true}"#,
        r#""node_modules/two":{"resolved":"two","link":true}"#,
        r#""one":{"dependencies":{"two":"file:../two"}}"#,
        r#""two":{"dependencies":{"a":"1"}}"#,
        r#""node_modules/a":{"version":"1.2.0"}"#,
    ]);
    join(&[
        ("package.json", r#"{"dependencies":{"one":"file:one"}}"#),
        ("package-lock.json", &lock),
        (
            "one/package.json",
            r#"{"dependencies":{"two":"file:../two"}}"#,
        ),
        ("two/package.json", two),
    ])
    .state("package.json")
}

#[test]
fn a_folder_that_another_one_leads_to_has_to_agree() {
    assert_eq!(through(r#"{"dependencies":{"a":"1"}}"#), "read");
    assert_eq!(through(r#"{"dependencies":{"a":"1","b":"1"}}"#), STALE);
}

#[test]
fn an_archive_or_a_copy_of_a_folder_is_not_compared() {
    for spec in ["file:a.tgz", "file:lib"] {
        let own = format!(r#"{{"dependencies":{{"lib":"{spec}"}}}}"#);
        let lock = v3(&[
            &format!(r#""":{own}"#),
            &format!(r#""node_modules/lib":{{"version":"1.0.0","resolved":"{spec}"}}"#),
        ]);
        assert_eq!(pair(&own, &lock).state("package.json"), NOT_COMPARED);
    }
}

#[test]
fn a_dependency_that_is_gone_is_stale() {
    let own = r#"{"dependencies":{"a":"^1.0.0"},"devDependencies":{"git":"o/git"}}"#;
    let own = own.replace("o/git", "git+ssh://git@host.example/o/git.git");
    assert_eq!(state_v3(&own, &own), "read");
    assert_eq!(state_v3(r#"{"dependencies":{"a":"^1.0.0"}}"#, &own), STALE);
}

/// A workspace with these members, each its fields now and as locked, and
/// what else the lockfile has.
fn members_now(root: &str, members: &[(&str, &str, &str)], more: &[&str]) -> Joined {
    let mut packages = vec![format!(r#""":{root}"#)];
    let mut files = vec![("package.json".to_string(), root.to_string())];
    for (name, now, locked) in members {
        files.push((format!("p/{name}/package.json"), format!("{{{now}}}")));
        packages.push(format!(r#""p/{name}":{{{locked}}}"#));
        packages.push(format!(
            r#""node_modules/{name}":{{"resolved":"p/{name}","link":true}}"#
        ));
    }
    packages.extend(more.iter().map(|m| m.to_string()));
    let packages: Vec<&str> = packages.iter().map(String::as_str).collect();
    files.push(("package-lock.json".into(), v3(&packages)));
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (&p[..], &t[..])).collect();
    join(&files)
}

#[test]
fn every_member_has_to_agree() {
    const A: &str = r#""node_modules/a":{"version":"1.2.0"}"#;
    let needs = r#""name":"x","dependencies":{"a":"1"}"#;
    let of = |y: &str, y_locked: &str| {
        let root = r#"{"workspaces":["p/*"]}"#;
        let members = [("x", needs, needs), ("y", y, y_locked)];
        members_now(root, &members, &[A]).state("p/x/package.json")
    };
    let y = r#""name":"y","dependencies":{"a":"1"}"#;
    assert_eq!(of(y, r#""dependencies":{"a":"1"}"#), "read");
    assert_eq!(of(y, ""), STALE);
    assert_eq!(of(r#""name":"y","dependencies":{"a":7}"#, ""), NOT_COMPARED);
    // Another one can take the place of a package.
    assert_eq!(of(r#""name":"a""#, ""), STALE);
    assert_eq!(of(r#""name":"y""#, ""), "read");
    // One that is no member any more.
    let left = r#"{"workspaces":["p/x"]}"#;
    let members = [("x", needs, needs), ("y", r#""name":"y""#, "")];
    let got = members_now(left, &members, &[A]);
    assert_eq!(got.state("p/x/package.json"), STALE);
}

/// npm gives a package of a registry the member only if its version is what
/// that asks for.
#[test]
fn a_member_that_a_registry_package_needs_keeps_its_version() {
    let of = |version: &str| {
        let root = r#"{"workspaces":["p/*"],"dependencies":{"a":"1"}}"#;
        let now = format!(r#""name":"b","version":"{version}""#);
        let a = r#""node_modules/a":{"version":"1.2.0","dependencies":{"b":"^1.0.0"}}"#;
        members_now(root, &[("b", &now, r#""version":"1.0.0""#)], &[a]).state("package.json")
    };
    assert_eq!(of("1.0.0"), "read");
    assert_eq!(of("2.0.0"), NOT_COMPARED);
}

// -------------------------------------------------------------- overrides

/// The state of a project that asks for `a` 1, which asks for `b` ^1, with
/// this `overrides` and this version of `b` in the lockfile.
fn overridden(overrides: &str, b: &str) -> String {
    let lock = v3(&[
        r#""":{"dependencies":{"a":"1"}}"#,
        r#""node_modules/a":{"version":"1.2.0","dependencies":{"b":"^1.0.0"}}"#,
        &format!(r#""node_modules/b":{{"version":"{b}"}}"#),
    ]);
    let manifest = format!(r#"{{"dependencies":{{"a":"1"}},"overrides":{overrides}}}"#);
    pair(&manifest, &lock).state("package.json")
}

#[test]
fn an_override_has_to_be_in_the_lockfile() {
    for (overrides, b, state) in [
        ("{}", "1.1.0", "read"),
        (r#"{"b":"1.1.0"}"#, "1.1.0", "read"),
        (r#"{"b":"2.0.0"}"#, "2.0.0", "read"),
        // It was added, changed, or taken away.
        (r#"{"b":"1.0.0"}"#, "1.1.0", STALE),
        (r#"{"b":"3.0.0"}"#, "2.0.0", STALE),
        ("{}", "2.0.0", STALE),
        (r#"{"c":"1.0.0"}"#, "1.1.0", "read"),
        (r#"{"b":{".":"1.0.0"}}"#, "1.1.0", STALE),
        (r#"{"b":{"c":"1.0.0"}}"#, "1.1.0", "read"),
        // For some only.
        (r#"{"a":{"b":"1.0.0"}}"#, "1.1.0", NOT_COMPARED),
        (r#"{"a":{"b":"1.1.0"}}"#, "1.1.0", "read"),
        (r#"{"gone":{"b":"1.0.0"}}"#, "1.1.0", "read"),
        (r#"{"b@^1.0.0":"1.0.0"}"#, "1.1.0", NOT_COMPARED),
        // Not a version.
        (r#"{"b":"o/b"}"#, "1.1.0", NOT_COMPARED),
        (r#"{"b":"npm:b@1.1.0"}"#, "1.1.0", NOT_COMPARED),
        (r#"{"b":7}"#, "1.1.0", NOT_COMPARED),
        // What the project asks for itself.
        (r#"{"b":"$a"}"#, "1.1.0", "read"),
        (r#"{"b":"$a"}"#, "2.0.0", STALE),
        (r#"{"b":"$gone"}"#, "1.1.0", NOT_COMPARED),
    ] {
        assert_eq!(overridden(overrides, b), state, "{overrides} with {b}");
    }
}

/// When it reads the lockfile npm holds a package of the repository to its
/// own ranges, and the peers of all packages.
#[test]
fn an_override_against_a_member_or_a_peer_is_not_compared() {
    let of = |parent: &str, b: &str| {
        let own = r#"{"dependencies":{"b":"2.0.0"}}"#;
        let own = if parent.contains("peer") {
            r#"{"dependencies":{"a":"1"}}"#
        } else {
            own
        };
        let lock = v3(&[
            &format!(r#""":{own}"#),
            r#""node_modules/a":{"version":"1.2.0","peerDependencies":{"b":"^1.0.0"}}"#,
            &format!(r#""node_modules/b":{{"version":"{b}"}}"#),
        ]);
        let manifest = own.replace("}}", r#"},"overrides":{"b":"1.x || 2.x || 3.x"}}"#);
        pair(&manifest, &lock).state("package.json")
    };
    assert_eq!(of("peer", "1.0.0"), "read");
    assert_eq!(of("peer", "2.0.0"), NOT_COMPARED);
    assert_eq!(of("own", "3.0.0"), NOT_COMPARED);
}

/// A package that comes with its own dependencies is taken as it is.
#[test]
fn what_a_package_brings_along_is_not_held_to_a_range() {
    let of = |mark: &str| {
        let lock = v3(&[
            r#""":{"dependencies":{"a":"1"}}"#,
            r#""node_modules/a":{"version":"1.2.0","dependencies":{"b":"^1.0.0"}}"#,
            &format!(r#""node_modules/a/node_modules/b":{{"version":"2.0.0"{mark}}}"#),
        ]);
        pair(r#"{"dependencies":{"a":"1"}}"#, &lock).state("package.json")
    };
    assert_eq!(of(""), STALE);
    assert_eq!(of(r#","inBundle":false"#), STALE);
    assert_eq!(of(r#","inBundle":true"#), "read");
    let old = |mark: &str| {
        let b = format!(r#""dependencies":{{"b":{{"version":"2.0.0"{mark}}}}}"#);
        let a = format!(r#""a":{{"version":"1.2.0","requires":{{"b":"^1.0.0"}},{b}}}"#);
        state_v1(r#"{"dependencies":{"a":"1"}}"#, &a)
    };
    assert_eq!(old(""), STALE);
    assert_eq!(old(r#","bundled":true"#), "read");
}

// ----------------------------------------- a root that is not understood

/// The state of the package in this folder, which has a lockfile left from
/// when it was alone, below a root with this `package.json`.
fn left_over(root: &str, dir: &str) -> String {
    let lock = v3(&[
        r#""":{"dependencies":{"a":"1"}}"#,
        r#""node_modules/a":{"version":"1.2.0"}"#,
    ]);
    let (manifest, own) = (
        format!("{dir}/package.json"),
        format!("{dir}/package-lock.json"),
    );
    let got = join(&[
        ("package.json", root),
        (&manifest, r#"{"dependencies":{"a":"1"}}"#),
        (&own, &lock),
    ]);
    format!("{} {}", got.lockfile(&manifest), got.state(&manifest))
}

#[test]
fn below_a_root_that_is_not_understood_nothing_is_compared() {
    let read = "p/a/package-lock.json read";
    let doubt = format!("p/a/package-lock.json {NOT_COMPARED}");
    for (root, want) in [
        ("{", &doubt[..]),
        (r#"{"workspaces":["p/{a,b}"]}"#, &doubt),
        (r#"{"workspaces":["{p,q}/*"]}"#, &doubt),
        (r#"{"workspaces":["p/[ab]"]}"#, &doubt),
        (r#"{"workspaces":["p/@(a|b)"]}"#, &doubt),
        (r#"{"workspaces":{"packages":["./p/{a,b}"]}}"#, &doubt),
        (r#"{"workspaces":["!p/{a,b}"]}"#, &doubt),
        (r#"{"workspaces":7}"#, &doubt),
        (r#"{"workspaces":[7]}"#, &doubt),
        (r#"{"workspaces":{"packages":7}}"#, &doubt),
        // These cannot name it.
        (r#"{"workspaces":["q/{a,b}"]}"#, read),
        (r#"{"workspaces":["p/b/{a,b}"]}"#, read),
        (r#"{"workspaces":["q/*"]}"#, read),
        (r#"{"workspaces":{}}"#, read),
        ("{}", read),
    ] {
        assert_eq!(left_over(root, "p/a"), want, "{root}");
    }
}

/// What names it first, from the package upwards, is its workspace.
#[test]
fn above_the_workspace_nothing_leaves_a_member_open() {
    let of = |outer: &str| {
        let lock = v3(&[
            r#""":{"workspaces":["p/*"]}"#,
            r#""node_modules/a":{"version":"1.2.0"}"#,
            r#""node_modules/x":{"resolved":"p/x","link":true}"#,
            r#""p/x":{"dependencies":{"a":"1"}}"#,
        ]);
        let x = r#"{"name":"x","dependencies":{"a":"1"}}"#;
        let outer = format!(r#"{{"workspaces":["{outer}"]}}"#);
        let got = join(&[
            ("package.json", &outer),
            ("w/package.json", r#"{"workspaces":["p/*"]}"#),
            ("w/package-lock.json", &lock),
            ("w/p/x/package.json", x),
        ]);
        got.state("w/p/x/package.json")
    };
    assert_eq!(of("w/p/{x,y}"), "read");
    // It can be a member itself.
    assert_eq!(of("{v,w}"), NOT_COMPARED);
}

/// The lockfile of such a root lacks a member that it may have.
#[test]
fn a_root_with_a_glob_that_is_not_read_is_not_compared() {
    let with = |glob: &str, has_own: bool| {
        let manifest = format!(r#"{{"workspaces":["{glob}"],"dependencies":{{"a":"1"}}}}"#);
        let lock = v3(&[
            r#""":{"dependencies":{"a":"1"}}"#,
            r#""node_modules/a":{"version":"1.2.0"}"#,
        ]);
        let mut files = vec![
            ("package.json", &manifest[..]),
            ("package-lock.json", &lock),
            ("p/a/package.json", r#"{"dependencies":{"b":"1"}}"#),
        ];
        files.extend(has_own.then_some(("p/a/package-lock.json", &lock[..])));
        let got = join(&files);
        let of = |m: &str| format!("{} {}", got.lockfile(m), got.state(m));
        [of("package.json"), of("p/a/package.json")]
    };
    let of = |glob: &str| with(glob, false);
    // Also if that has a lockfile of its own.
    let [root, _] = with("p/{a,b}", true);
    assert_eq!(root, format!("package-lock.json {NOT_COMPARED}"));
    let doubt = format!("package-lock.json {NOT_COMPARED}");
    assert_eq!(of("p/{a,b}"), [doubt.clone(), doubt]);
    let read = ["package-lock.json read".to_string(), "none none".into()];
    assert_eq!(of("q/{a,b}"), read);
}

/// Also below a file that the parser is not given: too large, or a link.
#[test]
fn below_a_file_that_was_not_given_nothing_is_compared() {
    use crate::parser::{EcosystemParser, FileKind, ParseInput};
    let id = crate::SnapshotId {
        repo_id: "acme/app".into(),
        ref_name: "refs/heads/main".into(),
        commit: "c1".into(),
    };
    let lock = v3(&[
        r#""":{"dependencies":{"a":"1"}}"#,
        r#""node_modules/a":{"version":"1.2.0"}"#,
    ]);
    let file = |path: &str, text: &str| SourceFile {
        path: path.into(),
        blob_oid: "b1".into(),
        kind: FileKind::Manifest,
        bytes: text.into(),
    };
    let files = [
        file("p/package-lock.json", &lock),
        file("p/package.json", r#"{"dependencies":{"a":"1"}}"#),
    ];
    for (unread, state) in [
        ("package.json", NOT_COMPARED_STATE),
        ("pnpm-workspace.yaml", NOT_COMPARED_STATE),
        ("q/package.json", StartsState::Read),
        ("p/x/package.json", StartsState::Read),
    ] {
        let out = crate::js::JsParser.parse(&ParseInput {
            snapshot: &id,
            files: &files,
            unread: &[unread.to_string()],
            gitlinks: &[],
            superproject_url: "https://example.test/x.git",
            limits: &Limits::DEFAULT,
        });
        assert_eq!(out.locks[0].modules[0].state, state, "{unread}");
    }
}

const NOT_COMPARED_STATE: StartsState = super::NOT_COMPARED;

/// Whatever the number of steps there are, a stale lockfile is never read,
/// and one that agrees is read once they are enough. Each part of the search
/// takes its steps: a glob, a folder that is named, and a folder above.
#[test]
fn too_few_steps_never_make_a_lockfile_read() {
    let root = r#"{"workspaces":["p/*","q/x"],"dependencies":{"lib":"file:lib"}}"#;
    let x = r#"{"name":"x","dependencies":{"a":"1"}}"#;
    let lock = v3(&[
        r#""":{"workspaces":["p/*","q/x"],"dependencies":{"lib":"file:lib"}}"#,
        r#""node_modules/a":{"version":"1.2.0"}"#,
        r#""node_modules/x":{"resolved":"q/x","link":true}"#,
        r#""q/x":{"dependencies":{"a":"1"}}"#,
        r#""node_modules/y":{"resolved":"p/y","link":true}"#,
        r#""p/y":{"dependencies":{"a":"1"}}"#,
        r#""node_modules/lib":{"resolved":"lib","link":true}"#,
        r#""lib":{"dependencies":{"a":"1"}}"#,
    ]);
    let state = |lib: &str, steps: usize| {
        crate::globs::MOST.set(steps);
        crate::globs::STEPS.set(0);
        let got = join(&[
            ("package.json", root),
            ("package-lock.json", &lock),
            ("q/x/package.json", x),
            ("p/y/package.json", &x.replace("\"x\"", "\"y\"")),
            ("lib/package.json", lib),
        ]);
        crate::globs::MOST.set(usize::MAX);
        let states = ["q/x/package.json", "p/y/package.json"].map(|m| got.state(m));
        (states, crate::globs::STEPS.get())
    };
    let good = r#"{"dependencies":{"a":"1"}}"#;
    let (states, all) = state(good, usize::MAX);
    assert_eq!(states, ["read", "read"]);
    // Each dependency of a folder counts for each lockfile that leads to it.
    let two = r#"{"dependencies":{"a":"1","b":"1"}}"#;
    assert_eq!(state(two, usize::MAX).1, all + 16);
    // A stale one, with the same number of steps.
    let stale = r#"{"dependencies":{"b":"1"}}"#;
    for most in 0..=all {
        let (states, _) = state(stale, most);
        assert!(!states.contains(&"read".to_string()), "{most}: {states:?}");
        let (states, _) = state(good, most);
        let partial = !states.iter().all(|s| s == "read");
        assert!(most < all || !partial, "{most}: {states:?}");
    }
    assert!(state(good, 3).0.iter().all(|s| s != "read"));
}
