//! Tests of the join of `package.json` files and npm lockfiles: one per
//! rule.

use super::*;
use crate::facts::locks::LockContent;
use crate::facts::locks::npm::address::BYTES_READ;
use crate::facts::locks::npm::config::{Engines, Npmrc};
use crate::facts::locks::tests::{Joined, join as join_as_it_is};

const STALE: &str = "partial stale_lockfile";
const NO_ENTRY: &str = "not_read stale_lockfile";
const NOT_COMPARED: &str = "partial declaration_not_compared";
const NO_PEER: &str = "partial peer_not_installed";
const NOT_REACHED: &str = "partial package_not_reached";
const MISSING: &str = "partial package_missing";
const NO_OPTIONAL: &str = "partial optional_not_recorded";
const BY_NPM: &str = "partial depends_on_npm_version";
/// The best state through a version 1 file.
const V1_AGREES: &str = "partial peers_not_recorded";

thread_local! {
    /// How often a text was read to see what it asks for.
    pub(super) static TEXTS_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Lets npm 12 fetch from everywhere, as the older versions do.
const FROM_EVERYWHERE: &str = "allow-git=all\nallow-remote=all\n";

/// These files, with a `.npmrc` beside each lockfile that lets every version of
/// npm fetch what is in it. The addresses in these tests are made up, and what
/// npm 12 allows by itself has tests of its own.
fn join(files: &[(&str, &str)]) -> Joined {
    let folders = files.iter().filter_map(|(path, _)| {
        let locks = ["package-lock.json", "npm-shrinkwrap.json"];
        locks.iter().find_map(|name| path.strip_suffix(name))
    });
    let mut settings: Vec<String> = folders.map(|dir| format!("{dir}.npmrc")).collect();
    settings.dedup();
    settings.retain(|path| files.iter().all(|(other, _)| other != path));
    let mut all = files.to_vec();
    all.extend(settings.iter().map(|path| (&path[..], FROM_EVERYWHERE)));
    join_as_it_is(&all)
}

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
            bundles: false,
            has_scripts: false,
            declared,
            only_bundled: Vec::new(),
        },
        in_force: true,
    }
}

fn alone(file: &SourceFile, project: Manifest<'_>, caps: &LockCaps) -> LockOccurrence {
    let work = RefCell::new(Work::new(usize::MAX));
    let rest = Rest {
        overrides: &[],
        members_known: true,
        is_changed: false,
        only_older: false,
        npm: &Npm::of(Engines::default(), Npmrc::Text(FROM_EVERYWHERE)),
        work: &work,
    };
    occurrence(file, &[project], rest, |_| None, &Limits::DEFAULT, caps)
}

/// The state of a `package.json` with these fields beside a version 3 file
/// whose own entry has `own`. What that asks for is installed: `a` is 1.2.0.
fn state_v3(manifest: &str, own: &str) -> String {
    let own_entry = format!(r#""":{own}"#);
    let mut packages = vec![&own_entry[..]];
    for (name, package) in [
        ("a", r#""node_modules/a":{"version":"1.2.0"}"#),
        (
            "alias",
            r#""node_modules/alias":{"name":"real","version":"1.2.0"}"#,
        ),
        (
            "git",
            r#""node_modules/git":{"version":"1.2.0","resolved":"git+ssh://git@host.example/o/git.git#0123"}"#,
        ),
    ] {
        // npm installs what is asked for.
        packages.extend(own.contains(&format!("\"{name}\":")).then_some(package));
    }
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
        let link = format!(r#""node_modules/x{i}":{{"resolved":"p/x{i}","link":true}}"#);
        packages.push(link);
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
        // npm takes none of these for what is asked for. A copy of its own
        // can be gone from the lockfile, or it was told to leave a peer.
        ("^9.0.0", "^9.0.0", B1, NOT_COMPARED),
        ("latest", "latest", B1, NOT_COMPARED),
        ("latest", "latest", b2, STALE),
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
        // No version may fit, and npm keeps the lockfile then.
        ("optionalDependencies", NOT_COMPARED),
        // npm can have been told not to install peers.
        ("peerDependencies", NO_PEER),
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
        (&plain, &plain, NO_PEER),
    ] {
        assert_eq!(state_v3(manifest, own), state, "{own} to {manifest}");
    }
    // One that is installed and now optional can be left out.
    let [plain, optional] = [plain, optional].map(|m| m.replace("gone", "a"));
    assert_eq!(state_v3(&optional, &plain), STALE);
    // By the lockfile nothing else needs it: npm 11 takes such a one away and
    // npm 10 keeps it.
    assert_eq!(state_v3(&plain, &optional), NOT_COMPARED);
    assert_eq!(state_v3(&optional, &optional), NOT_COMPARED);
}

// -------------------------------------------------------------- version 1

#[test]
fn a_version_1_file_starts_at_the_direct_dependencies() {
    let got = pair(
        r#"{"dependencies":{"left":"^1.0.0"},"devDependencies":{"lint":"~5.0.0"},
            "optionalDependencies":{"twin":"2.x"}}"#,
        include_str!("../../fixtures/npm-v1.json"),
    );
    assert_eq!(got.state("package.json"), V1_AGREES);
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
    for (section, state) in [
        ("dependencies", STALE),
        ("devDependencies", STALE),
        ("optionalDependencies", NOT_COMPARED),
    ] {
        // `b` is only installed inside `a`.
        let manifest = format!(r#"{{"{section}":{{"a":"1","b":"1"}}}}"#);
        assert_eq!(state_v1(&manifest, a), state, "{section}");
    }
}

#[test]
fn a_version_1_file_without_dependencies_goes_with_a_module_that_has_none() {
    let lock = r#"{"name":"x","version":"1.0.0","lockfileVersion":1}"#;
    let state = |manifest: &str| pair(manifest, lock).state("package.json");
    assert_eq!(state(r#"{"name":"x"}"#), "read");
    assert_eq!(state(r#"{"dependencies":{"a":"1"}}"#), STALE);
    // Some versions of npm install a peer, others do not.
    assert_eq!(state(r#"{"peerDependencies":{"a":"1"}}"#), NO_PEER);
    let optional = r#"{"peerDependencies":{"a":"1"},
        "peerDependenciesMeta":{"a":{"optional":true}}}"#;
    assert_eq!(state(optional), "read");
}

/// An optional peer of the project need not be there. If it is, npm holds it
/// to its range.
#[test]
fn an_optional_peer_in_a_version_1_file_is_held_to_its_range() {
    let of = |peer: &str| {
        let manifest = format!(
            r#"{{"dependencies":{{"a":"1"}},"peerDependencies":{{{peer}}},
                "peerDependenciesMeta":{{"c":{{"optional":true}}}}}}"#
        );
        let lock = v1(&[
            r#""a":{"version":"1.2.0","requires":{"c":"^1.0.0"}}"#,
            r#""c":{"version":"1.0.0"}"#,
        ]);
        let got = pair(&manifest, &lock);
        // It does not say why the package is there.
        assert_eq!(got.starts("package.json"), ["a@1.2.0 Direct(Normal)"]);
        got.state("package.json")
    };
    assert_eq!(of(r#""c":"1""#), V1_AGREES);
    assert_eq!(of(r#""c":"^2.0.0""#), NOT_COMPARED);
    // Another section decides then.
    assert_eq!(of(r#""c":"^2.0.0","a":"9""#), NOT_COMPARED);
}

#[test]
fn a_version_1_range_that_moved_is_stale() {
    for (version, range, state) in [
        ("1.2.0", "^1.0.0", V1_AGREES),
        ("1.2.0", "", V1_AGREES),
        ("1.2.0", "^2.0.0", STALE),
        ("1.2.0", "<1", STALE),
        // An operator before a wildcard.
        ("2.1.0", "<2.x", STALE),
        ("1.5.0", ">1.x", STALE),
        ("1.2.5", "<1.2.x", STALE),
        ("1.0.0", ">*", STALE),
        ("1.0.0", "<x", STALE),
        ("2.5.0", ">=1.x", V1_AGREES),
        ("1.9.0", "^1.2.x", V1_AGREES),
        // A pre-release is only in a range that names one.
        ("2.0.0-rc.1", "^1.0.0", STALE),
        ("2.0.0-rc.1", "^2.0.0-rc.0", V1_AGREES),
        ("2.0.0-rc.1", "*", V1_AGREES),
        ("1.2.0-rc.1", ">=1.0.0 <11.2.0-rc.0", STALE),
        // One that another alternative names does not count.
        ("2.0.0-rc.0", "^1 || ^2.0.0-rc.1", STALE),
        ("2.0.0-rc.0", ">=1 || ^2.0.0-rc.1", STALE),
        ("2.0.0-rc.2", "^1 || ^2.0.0-rc.1", V1_AGREES),
        // These are texts for npm: `rc10` is below `rc2`, and `RC` below `beta`.
        ("1.0.0-rc10", ">=1.0.0-rc2", STALE),
        ("1.0.0-RC.1", ">=1.0.0-beta.1", STALE),
        ("1.0.0-rc.1", ">=1.0.0-beta.2 <2", V1_AGREES),
        ("npm:real@1.2.0", "npm:real@^1.0.0", V1_AGREES),
        ("npm:real@1.2.0", "npm:real", V1_AGREES),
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
        ("https://host.example/a.tgz", url.to_string(), V1_AGREES),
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
        // It can be a member of the workspace, which the root always has.
        ("^1.0.0", path.to_string(), NOT_COMPARED),
        (
            "git+ssh://git@github.com/o/a.git#v1",
            format!(r#"{git},"from":"git+ssh://git@github.com/o/a.git#v1""#),
            V1_AGREES,
        ),
        (
            "git+ssh://git@github.com/o/a.git#v1",
            format!(r#"{git},"from":"a@git+ssh://git@github.com/o/a.git#v1""#),
            V1_AGREES,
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
        ("o/a#v1", format!(r#"{hosted},"from":"github:o/a#v1""#), V1_AGREES),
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
    // npm writes such a file if it is told to.
    assert_eq!(got.state("p/x/package.json"), NOT_COMPARED);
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
                r#""node_modules/p":{"resolved":"p","link":true}"#,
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
    assert_eq!(got.state("p/x/package.json"), V1_AGREES);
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
    for (text, best) in [(lock, StartsState::Read), (nested, NO_WORD_OF_PEERS)] {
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
        assert_eq!(state(9), best, "{text}");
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
    // Once at the workspace, and at each package that may be a member.
    let cap = |d: &&crate::Diagnostic| d.code == crate::DiagCode::CountCap;
    let (said, others): (Vec<_>, Vec<_>) = got.0.diagnostics.iter().partition(cap);
    assert_eq!(said.len(), 1);
    assert_eq!(said[0].provenance.path, "package.json");
    assert!(!others.is_empty());
    for d in others {
        assert_eq!(d.message, crate::model::not_in_full::WORK);
        assert_ne!(d.provenance.path, "package.json");
    }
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
    // read, one for the search that tells the tools apart, and one more for
    // the parent, from which the path is as long as the glob.
    assert_eq!(steps(100), 4 * (100 * 99 / 2) + 99);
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
    let resolved = format!("https://registry.example/a/-/a-{locked}.tgz");
    let a = format!(r#"{{"version":"{locked}","resolved":"{resolved}"}}"#);
    let text = match version {
        1 => format!(r#"{{"lockfileVersion":1,"requires":true,"dependencies":{{"a":{a}}}}}"#),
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

/// The best state through a file of each version.
const BEST: [(u32, StartsState); 2] = [(1, NO_WORD_OF_PEERS), (3, StartsState::Read)];

/// The comparisons of an npm lockfile are capped as well, in all and in
/// proportion to its declarations and entries.
#[test]
fn the_comparisons_of_a_lockfile_are_capped() {
    use crate::facts::locks::join::NOT_COMPARED;
    let ranges = ["^1.0.0", "^1.1.0", "^1.2.0"];
    for (version, best) in BEST {
        let of = |comparisons, candidates| {
            let caps = LockCaps {
                comparisons,
                candidates,
                ..LockCaps::DEFAULT
            };
            state_under(version, "1.2.0", &ranges, &caps)
        };
        assert_eq!(of(3, 64), best);
        assert_eq!(of(2, 64), NOT_COMPARED);
        assert_eq!(of(1000, 0), NOT_COMPARED);
        // One for each declaration would do; there is one for each entry too.
        assert_eq!(of(1000, 1), best);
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
    for (version, best) in BEST {
        let of = |locked, range| state_under(version, locked, &[range], &LockCaps::DEFAULT);
        assert_eq!(of("one", "^1"), NOT_COMPARED);
        assert_eq!(of("1.0.0", "^1"), best);
        assert_eq!(of("one", "*"), best);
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
    // npm does not list what such a folder needs.
    assert_eq!(beside(a, &format!("{{{a}}}")), MISSING);
    let optional = r#""optionalDependencies":{"a":"1"}"#;
    assert_eq!(beside(optional, &format!("{{{optional}}}")), MISSING);
    // Also what only its development needs: `npm ls` calls that missing.
    let dev = r#""devDependencies":{"a":"1"}"#;
    assert_eq!(beside(dev, &format!("{{{dev}}}")), MISSING);
    assert_eq!(beside("", &format!("{{{a}}}")), NOT_COMPARED);
    assert_eq!(beside(a, r#"{"dependencies":{"a":"2"}}"#), NOT_COMPARED);
    assert_eq!(beside(a, "{}"), NOT_COMPARED);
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
    assert_eq!(
        through(r#"{"dependencies":{"a":"1","b":"1"}}"#),
        NOT_COMPARED
    );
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

/// A folder that the project asked for by its path, and by its name since. npm
/// 10 and npm 11 write the new text and keep the folder, however often they lock
/// again. The same for a member that is none any more and that another one asks
/// for by its name.
#[test]
fn a_folder_that_npm_keeps_for_its_name_is_not_out_of_date() {
    let lib = r#"{"name":"lib","version":"1.0.0"}"#;
    let of = |now: &str, locked: &str| {
        let project = |spec: &str| format!(r#"{{"dependencies":{{"lib":"{spec}"}}}}"#);
        let lock = v3(&[
            &format!(r#""":{}"#, project(locked)),
            &format!(r#""lib":{lib}"#),
            r#""node_modules/lib":{"resolved":"lib","link":true}"#,
        ]);
        join(&[
            ("package.json", &project(now)),
            ("package-lock.json", &lock),
            ("lib/package.json", lib),
        ])
        .state("package.json")
    };
    assert_eq!(of("file:lib", "file:lib"), "read");
    assert_eq!(of("^1.0.0", "^1.0.0"), NOT_COMPARED);
    assert_eq!(of("*", "*"), NOT_COMPARED);
    // npm takes the one of the registry.
    assert_eq!(of("^2.0.0", "file:lib"), STALE);
    assert_eq!(of("latest", "file:lib"), STALE);

    let y = r#""name":"y","version":"1.0.0""#;
    let member = |x: &str, root: &str| {
        let x = format!(r#""name":"x","dependencies":{{{x}}}"#);
        let a = r#""node_modules/a":{"version":"1.2.0"}"#;
        members_now(root, &[("x", &x, &x), ("y", y, y)], &[a]).state("p/x/package.json")
    };
    let one = r#"{"workspaces":["p/x"]}"#;
    assert_eq!(member(r#""a":"1","y":"^1.0.0""#, one), NOT_COMPARED);
    // Nobody asks for it, and both versions of npm write that down.
    assert_eq!(member(r#""a":"1""#, one), STALE);
}

/// npm 10 keeps the entry of a folder that nobody asks for any more, and marks
/// it as extraneous. npm 11 takes it away.
#[test]
fn a_folder_that_npm_10_leaves_behind_is_not_out_of_date() {
    let of = |mark: &str| {
        let own = r#"{"dependencies":{"a":"1"}}"#;
        let lib = r#""name":"lib","version":"1.0.0","dependencies":{"b":"1"}"#;
        let lock = v3(&[
            &format!(r#""":{own}"#),
            &format!(r#""lib":{{{lib}{mark}}}"#),
            r#""node_modules/a":{"version":"1.2.0"}"#,
        ]);
        join(&[
            ("package.json", own),
            ("package-lock.json", &lock),
            ("lib/package.json", &format!("{{{lib}}}")),
        ])
        .state("package.json")
    };
    assert_eq!(of(r#","extraneous":true"#), NOT_COMPARED);
    assert_eq!(of(""), STALE);
}

/// Two folders that ask for each other and that nobody else asks for are kept
/// by no version of npm.
#[test]
fn folders_that_only_ask_for_each_other_are_out_of_date() {
    let root = r#"{"workspaces":["p/x"]}"#;
    let x = r#""name":"x","dependencies":{"a":"1"}"#;
    let y = r#""name":"y","version":"1.0.0","dependencies":{"z":"1"}"#;
    let z = r#""name":"z","version":"1.0.0","dependencies":{"y":"1"}"#;
    let a = r#""node_modules/a":{"version":"1.2.0"}"#;
    let got = members_now(root, &[("x", x, x), ("y", y, y), ("z", z, z)], &[a]);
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
        // One that npm does not take for any.
        (r#"{"b":"*"}"#, "1.1.0", "read"),
        (r#"{"b":"*"}"#, "2.0.0", NOT_COMPARED),
        (r#"{"b":""}"#, "2.0.0", NOT_COMPARED),
        (r#"{"b":{".":"*"}}"#, "2.0.0", NOT_COMPARED),
        // It was added, changed, or taken away.
        (r#"{"b":"1.0.0"}"#, "1.1.0", NOT_COMPARED),
        (r#"{"b":"3.0.0"}"#, "2.0.0", NOT_COMPARED),
        ("{}", "2.0.0", NOT_COMPARED),
        (r#"{"c":"1.0.0"}"#, "1.1.0", "read"),
        (r#"{"b":{".":"1.0.0"}}"#, "1.1.0", NOT_COMPARED),
        (r#"{"b":{"c":"1.0.0"}}"#, "1.1.0", "read"),
        // For some only.
        (r#"{"a":{"b":"1.0.0"}}"#, "1.1.0", NOT_COMPARED),
        (r#"{"a":{"b":"1.1.0"}}"#, "1.1.0", "read"),
        (r#"{"gone":{"b":"1.0.0"}}"#, "1.1.0", "read"),
        (r#"{"b@^1.0.0":"1.0.0"}"#, "1.1.0", NOT_COMPARED),
        // Without a text for `b` itself npm takes the range of the key.
        (r#"{"b@1.0.0":{"c":"1.0.0"}}"#, "1.1.0", NOT_COMPARED),
        // Not a version.
        (r#"{"b":"o/b"}"#, "1.1.0", NOT_COMPARED),
        (r#"{"b":"npm:b@1.1.0"}"#, "1.1.0", NOT_COMPARED),
        (r#"{"b":7}"#, "1.1.0", NOT_COMPARED),
        // What the project asks for itself.
        (r#"{"b":"$a"}"#, "1.1.0", "read"),
        (r#"{"b":"$a"}"#, "2.0.0", NOT_COMPARED),
        (r#"{"b":"$gone"}"#, "1.1.0", NOT_COMPARED),
    ] {
        assert_eq!(overridden(overrides, b), state, "{overrides} with {b}");
    }
}

/// The state of a project that asks for `m` and `n`, which both ask for `x`
/// ^1, with this `overrides`. The lockfile has only `x` 2.0.0, which a rule for
/// all has put there.
fn ruled(overrides: &str) -> String {
    let own = r#""dependencies":{"m":"1","n":"1","l":"*"}"#;
    let asks = r#""version":"1.0.0","dependencies":{"x":"^1"}"#;
    let lock = v3(&[
        &format!(r#""":{{{own}}}"#),
        &format!(r#""node_modules/m":{{{asks}}}"#),
        &format!(r#""node_modules/n":{{{asks}}}"#),
        r#""node_modules/l":{"version":"1.0.0"}"#,
        r#""node_modules/x":{"version":"2.0.0"}"#,
    ]);
    let manifest = format!(r#"{{{own},"overrides":{{{overrides}}}}}"#);
    pair(&manifest, &lock).state("package.json")
}

/// A rule that gives nothing takes a package out of a wider one, and npm looks
/// for another version there.
#[test]
fn a_rule_that_gives_nothing_counts_beside_another_one() {
    assert_eq!(ruled(r#""x":"2.0.0""#), "read");
    for exempt in [
        r#""m":{"x":"*"}"#,
        r#""m":{"x":""}"#,
        r#""m@1":{"x":"*"}"#,
        r#""x@1":"*""#,
        r#""x@1":"""#,
        r#""m":{".":"1","x":"*"}"#,
        r#""m":{"x":{".":"*"}}"#,
        r#""n":{"m":{"x":"*"}}"#,
        // It says something of `y` alone, and npm takes `x` out as well.
        r#""m":{"x":{"y":"1.0.0"}}"#,
        // Here npm takes the range of the key.
        r#""x@1":{"y":"1.0.0"}"#,
    ] {
        let state = ruled(&format!(r#""x":"2.0.0",{exempt}"#));
        assert_eq!(state, NOT_COMPARED, "{exempt}");
    }
    // Below a package that is not there it says nothing.
    assert_eq!(ruled(r#""x":"2.0.0","gone":{"x":"*"}"#), "read");
    // It was the only one, and the wider one is gone.
    assert_eq!(ruled(r#""x":"*""#), NOT_COMPARED);
    assert_eq!(ruled(r#""m":{"x":"*"}"#), NOT_COMPARED);
}

/// A rule for some leaves the others with what they ask for.
#[test]
fn a_rule_for_some_does_not_account_for_the_others() {
    for rule in [
        r#""m":{"x":"2.0.0"}"#,
        r#""x@3":"2.0.0""#,
        // Any version, but only for `m`.
        r#""m":{"x":"$l"}"#,
    ] {
        assert_eq!(ruled(rule), NOT_COMPARED, "{rule}");
    }
    // What `$l` leads to is any version, and that is no exemption.
    assert_eq!(ruled(r#""x":"$l""#), "read");
}

/// The state of a project with this `overrides` and these fields, that asks for
/// `a`, which has these fields and asks for `b` ^1, of which the lockfile has
/// this version and fields.
fn beside_a_bundle(overrides: &str, own: &str, a: &str, b: &str) -> String {
    let asked = r#""dependencies":{"a":"1"}"#;
    let lock = v3(&[
        &format!(r#""":{{{asked}}}"#),
        &format!(r#""node_modules/a":{{"version":"1.0.0","dependencies":{{"b":"^1"}}{a}}}"#),
        &format!(r#""node_modules/a/node_modules/b":{{{b}}}"#),
    ]);
    let manifest = format!(r#"{{{asked}{own},"overrides":{{{overrides}}}}}"#);
    pair(&manifest, &lock).state("package.json")
}

/// npm holds no override to what comes with a package, whether that is one of
/// a registry or the project itself, so a fresh lockfile can differ from it.
#[test]
fn an_override_for_a_bundled_package_does_not_make_a_lockfile_stale() {
    let one = r#""b":"1.0.0""#;
    let two = r#""b":"2.0.0""#;
    let (v1, v2) = (r#""version":"1.0.0""#, r#""version":"2.0.0""#);
    let (list, mark) = (r#","bundleDependencies":["b"]"#, r#","inBundle":true"#);
    let own = r#","bundleDependencies":["a"]"#;
    assert_eq!(beside_a_bundle(two, "", "", v1), NOT_COMPARED);
    assert_eq!(beside_a_bundle(two, "", "", v2), "read");
    let marked = format!("{v1}{mark}");
    assert_eq!(beside_a_bundle(two, "", list, &marked), NOT_COMPARED);
    assert_eq!(beside_a_bundle(one, "", list, &marked), "read");
    assert_eq!(beside_a_bundle(two, own, mark, &marked), NOT_COMPARED);
    assert_eq!(beside_a_bundle(one, own, mark, &marked), "read");
    // The project names it now, and did not when the lockfile was written.
    for own in [
        own,
        r#","bundledDependencies":["a"]"#,
        r#","bundleDependencies":true"#,
    ] {
        assert_eq!(beside_a_bundle(two, own, "", v2), NOT_COMPARED, "{own}");
    }
    for own in [
        r#","bundleDependencies":[]"#,
        r#","bundleDependencies":false"#,
        r#","bundleDependencies":null"#,
    ] {
        assert_eq!(beside_a_bundle(two, own, "", v2), "read", "{own}");
    }
    // The same for a package that has a lockfile of its own, and for what is
    // below one.
    let locks = r#","hasShrinkwrap":true"#;
    assert_eq!(
        beside_a_bundle(two, "", "", &format!("{v2}{locks}")),
        NOT_COMPARED
    );
    assert_eq!(beside_a_bundle(two, "", locks, v1), NOT_COMPARED);
    assert_eq!(beside_a_bundle(two, "", locks, v2), NOT_COMPARED);
    assert_eq!(beside_a_bundle(one, "", locks, v1), "read");
}

/// A lockfile that a project has besides decides on nothing in this one.
#[test]
fn a_mark_at_the_project_itself_leaves_its_packages_compared() {
    let lock = v3(&[
        r#""":{"dependencies":{"a":"1"},"hasShrinkwrap":true}"#,
        r#""node_modules/a":{"version":"1.0.0","dependencies":{"b":"^1"}}"#,
        r#""node_modules/b":{"version":"2.0.0"}"#,
    ]);
    let got = pair(r#"{"dependencies":{"a":"1"}}"#, &lock);
    assert_eq!(got.state("package.json"), NOT_COMPARED);
}

/// A rule can stand below a package of the repository, by its own name.
#[test]
fn an_override_below_a_member_counts() {
    let of = |below: &str| {
        let root = r#"{"workspaces":["p/*"]}"#;
        let x = r#""name":"x","dependencies":{"b":"1"}"#;
        let mut packages = vec![format!(r#""":{root}"#)];
        packages.push(r#""node_modules/x":{"resolved":"p/x","link":true}"#.into());
        packages.push(format!(r#""p/x":{{{x}}}"#));
        packages.push(r#""node_modules/b":{"version":"1.1.0"}"#.into());
        let packages: Vec<&str> = packages.iter().map(String::as_str).collect();
        // npm leaves out a name that is the folder's.
        let lock = v3(&packages).replace(r#""name":"x","#, "");
        let root = root.replace(
            "]}",
            &format!(r#"],"overrides":{{"{below}":{{"b":"1.0.0"}}}}}}"#),
        );
        join(&[
            ("package.json", &root),
            ("package-lock.json", &lock),
            ("p/x/package.json", &format!("{{{x}}}")),
        ])
        .state("p/x/package.json")
    };
    assert_eq!(of("x"), NOT_COMPARED);
    assert_eq!(of("y"), "read");
    // One without a name goes by that of its folder.
    let of = |below: &str| {
        let x = r#"{"dependencies":{"b":"1"}}"#;
        let root = format!(r#"{{"workspaces":["p/*"],"overrides":{{"{below}":{{"b":"1.0.0"}}}}}}"#);
        let lock = v3(&[
            r#""":{"workspaces":["p/*"]}"#,
            r#""node_modules/x":{"resolved":"p/x","link":true}"#,
            &format!(r#""p/x":{x}"#),
            r#""node_modules/b":{"version":"1.1.0"}"#,
        ]);
        join(&[
            ("package.json", &root),
            ("package-lock.json", &lock),
            ("p/x/package.json", x),
        ])
        .state("p/x/package.json")
    };
    assert_eq!(of("x"), NOT_COMPARED);
    assert_eq!(of("y"), "read");
}

// ----------------------------------------------- where a package comes from

/// The state of a project that asks for `q` and for `x` by this address, where
/// `q` asks for `x` with this text and the lockfile has one `x` for both.
fn shared(address: &str, x: &str, asked: &str) -> String {
    let own = format!(r#"{{"dependencies":{{"q":"1","x":"{address}"}}}}"#);
    let lock = v3(&[
        &format!(r#""":{own}"#),
        &format!(r#""node_modules/q":{{"version":"1.0.0","dependencies":{{"x":"{asked}"}}}}"#),
        &format!(r#""node_modules/x":{{{x}}}"#),
    ]);
    pair(&own, &lock).state("package.json")
}

/// A package from an address is held to the range of whoever finds it. The copy
/// that fitted can be gone from the lockfile.
#[test]
fn a_package_from_an_address_is_held_to_a_range() {
    let url = "https://host.example/x.tgz";
    let git = "git+ssh://git@host.example/o/x.git";
    for (address, resolved) in [(url, url.to_string()), (git, format!("{git}#0123"))] {
        let of = |version: &str, asked| {
            let x = format!(r#""resolved":"{resolved}"{version}"#);
            shared(address, &x, asked)
        };
        let (one, three) = (r#","version":"1.0.0""#, r#","version":"3.1.0""#);
        assert_eq!(of(three, "^3"), "read", "{address}");
        assert_eq!(of(one, "^3"), NOT_COMPARED, "{address}");
        assert_eq!(of(one, "*"), "read", "{address}");
        assert_eq!(of(one, address), "read", "{address}");
        assert_eq!(of(one, "https://host.example/other.tgz"), NOT_COMPARED);
    }
    let none = format!(r#""resolved":"{git}#0123""#);
    assert_eq!(shared(git, &none, "^3"), NOT_COMPARED);
    // Version 1 has the address in the place of the version.
    let old = |asked: &str| {
        let manifest = format!(r#"{{"dependencies":{{"q":"1","x":"{url}"}}}}"#);
        let q = format!(r#""q":{{"version":"1.0.0","requires":{{"x":"{asked}"}}}}"#);
        state_v1(&manifest, &format!(r#"{q},"x":{{"version":"{url}"}}"#))
    };
    assert_eq!(old("^3"), NOT_COMPARED);
    assert_eq!(old("*"), V1_AGREES);
    assert_eq!(old(url), V1_AGREES);
    assert_eq!(old("https://host.example/other.tgz"), NOT_COMPARED);
}

/// The other way round: whoever asks for an address has to get what is there.
#[test]
fn an_address_is_held_to_where_a_package_is_from() {
    let of = |spec: &str, x: &str| {
        let own = format!(r#"{{"dependencies":{{"x":"{spec}"}}}}"#);
        let lock = v3(&[
            &format!(r#""":{own}"#),
            &format!(r#""node_modules/x":{{"version":"1.0.0"{x}}}"#),
        ]);
        pair(&own, &lock).state("package.json")
    };
    let from = |address: &str| format!(r#","resolved":"{address}""#);
    let commit = "0123456789012345678901234567890123456789";
    let hub = from(&format!("git+ssh://git@github.com/o/x.git#{commit}"));
    let registry = from("https://registry.example/x/-/x-1.0.0.tgz");
    for spec in [
        "o/x",
        "github:o/x#main",
        "git+https://github.com/o/x.git",
        "https://github.com/o/x",
        "https://github.com/o/x/tree/main",
        "o/x#semver:^1",
        &format!("o/x#{commit}"),
    ] {
        assert_eq!(of(spec, &hub), "read", "{spec}");
        assert_eq!(of(spec, &registry), NOT_COMPARED, "{spec}");
        assert_eq!(of(spec, ""), NOT_COMPARED, "{spec}");
    }
    for spec in [
        "o/y",
        "o/x#semver:^2",
        &format!("o/x#{}", commit.replace('9', "8")),
        "https://host.example/x.tgz",
        // It leads to no package of a registry.
        "latest",
    ] {
        assert_eq!(of(spec, &hub), NOT_COMPARED, "{spec}");
    }
    assert_eq!(of("latest", &registry), "read");
    assert_eq!(of("latest", ""), NOT_COMPARED);
}

/// A folder that is asked for by its path has to be the one that is found.
#[test]
fn a_path_is_held_to_the_folder_that_it_leads_to() {
    let of = |x: &str| {
        let root = r#"{"dependencies":{"a":"file:a","x":"file:x"}}"#;
        let a = format!(r#"{{"name":"a","version":"1.0.0","dependencies":{{"x":"{x}"}}}}"#);
        let x = r#"{"name":"x","version":"1.0.0"}"#;
        let lock = v3(&[
            &format!(r#""":{root}"#),
            &format!(r#""a":{a}"#),
            &format!(r#""x":{x}"#),
            &format!(r#""y":{x}"#),
            r#""node_modules/a":{"resolved":"a","link":true}"#,
            r#""node_modules/x":{"resolved":"x","link":true}"#,
            r#""node_modules/z":{"resolved":"y","link":true}"#,
        ]);
        let root = root.replace("}}", r#","z":"file:y"}}"#);
        let lock = lock.replacen("}}", r#","z":"file:y"}}"#, 1);
        join(&[
            ("package.json", &root),
            ("package-lock.json", &lock),
            ("a/package.json", &a),
            ("x/package.json", x),
            ("y/package.json", x),
        ])
        .state("package.json")
    };
    assert_eq!(of("file:../x"), "read");
    assert_eq!(of("file:../y"), NOT_COMPARED);
}

/// A member has the place of its name, and one from a registry that asks for it
/// has to fit.
#[test]
fn a_member_is_held_to_the_range_of_a_registry_package() {
    let of = |range: &str| {
        let root = r#"{"workspaces":["p/*"],"dependencies":{"q":"1"}}"#;
        let b = r#"{"name":"b","version":"1.0.0"}"#;
        let lock = v3(&[
            &format!(r#""":{root}"#),
            &format!(r#""node_modules/q":{{"version":"1.0.0","dependencies":{{"b":"{range}"}}}}"#),
            r#""node_modules/b":{"resolved":"p/b","link":true}"#,
            &format!(r#""p/b":{b}"#),
        ]);
        join(&[
            ("package.json", root),
            ("package-lock.json", &lock),
            ("p/b/package.json", b),
        ])
        .state("package.json")
    };
    assert_eq!(of("^1"), "read");
    assert_eq!(of("^3"), NOT_COMPARED);
    assert_eq!(of("latest"), NOT_COMPARED);
}

/// npm goes by the version alone: a package that stands for another one under
/// its name counts for whoever finds it there.
#[test]
fn a_package_under_an_alias_is_not_out_of_date() {
    for section in ["dependencies", "optionalDependencies", "peerDependencies"] {
        let of = |version: &str, asked: &str| {
            let own = r#"{"dependencies":{"q":"1","x":"npm:real@1"}}"#;
            let q = format!(r#""version":"1.0.0","{section}":{{"x":"{asked}"}}"#);
            let lock = v3(&[
                &format!(r#""":{own}"#),
                &format!(r#""node_modules/q":{{{q}}}"#),
                &format!(r#""node_modules/x":{{"name":"real","version":"{version}"}}"#),
            ]);
            pair(own, &lock).state("package.json")
        };
        assert_eq!(of("1.0.0", "npm:real@^1"), "read", "{section}");
        assert_eq!(of("1.0.0", "^1"), "read", "{section}");
        assert_eq!(of("1.0.0", "*"), "read", "{section}");
        assert_eq!(of("1.0.0", "^2"), NOT_COMPARED, "{section}");
        // What a tag leads to now is not known.
        assert_eq!(of("1.0.0", "latest"), NOT_COMPARED, "{section}");
        assert_eq!(of("1.0.0", "npm:other@^1"), NOT_COMPARED, "{section}");
    }
}

/// It is not taken for what an override gives, which is a package of that name.
#[test]
fn a_package_under_an_alias_is_not_what_an_override_gives() {
    let of = |x: &str| {
        let own = r#""dependencies":{"p":"1","q":"1"}"#;
        let lock = v3(&[
            &format!(r#""":{{{own}}}"#),
            r#""node_modules/p":{"version":"1.0.0","dependencies":{"x":"npm:real@1"}}"#,
            r#""node_modules/q":{"version":"1.0.0","dependencies":{"x":"^1"}}"#,
            &format!(r#""node_modules/x":{{{x}"version":"1.0.0"}}"#),
        ]);
        let now = format!(r#"{{{own},"overrides":{{"x":"1.0.0"}}}}"#);
        pair(&now, &lock).state("package.json")
    };
    assert_eq!(of(r#""name":"real","#), NOT_COMPARED);
    assert_eq!(of(""), "read");
}

/// Of a name in several sections the last one that npm reads decides.
#[test]
fn a_name_in_several_sections_is_held_to_the_last_one() {
    let of = |first: &str, second: &str| {
        let own = format!(r#"{{"{first}":{{"a":"^1"}},"{second}":{{"a":"^3"}}}}"#);
        let a = r#""node_modules/a":{"version":"3.0.0"}"#;
        let new = pair(&own, &v3(&[&format!(r#""":{own}"#), a]));
        let old = pair(&own, &v1(&[r#""a":{"version":"3.0.0"}"#]));
        [new.state("package.json"), old.state("package.json")]
    };
    let all = [
        "peerDependencies",
        "dependencies",
        "optionalDependencies",
        "devDependencies",
    ];
    for (i, first) in all.iter().enumerate() {
        for second in &all[i + 1..] {
            assert_eq!(of(first, second), ["read", V1_AGREES], "{first} {second}");
            let state = match *second {
                "optionalDependencies" => NOT_COMPARED,
                _ => STALE,
            };
            assert_eq!(of(second, first), [state; 2], "{second} {first}");
        }
    }
    // It is still needed for both.
    let own = r#"{"dependencies":{"a":"^1"},"devDependencies":{"a":"^3"}}"#;
    let got = pair(own, &v1(&[r#""a":{"version":"3.0.0"}"#]));
    let starts = got.starts("package.json");
    assert_eq!(starts.len(), 2, "{starts:?}");
}

/// A member that has another name now is not what is asked for.
#[test]
fn a_member_counts_by_its_own_name() {
    let entry = LockEntry {
        version: "1.0.0".into(),
        source: EntrySource::Local,
        ..LockEntry::default()
    };
    let asks = Declared {
        kind: EdgeKind::Normal,
        name: "b",
        spec: "^1.0.0",
        optional_peer: false,
    };
    let of = |name| {
        let member = Package {
            dir: "p/b".into(),
            name,
            version: Some("1.0.0"),
            in_full: true,
            bundles: false,
            has_scripts: false,
            declared: Vec::new(),
            only_bundled: Vec::new(),
        };
        let mut ranges = Ranges::new(Ecosystem::Npm, 1, &LockCaps::DEFAULT);
        on_member(&asks, "^1.0.0", &entry, Some(&member), false, &mut ranges)
    };
    assert_eq!(of(Some("b")), StartsState::Read);
    // Another folder can be linked under the name. If the member was renamed
    // its own link is not there.
    assert_eq!(of(Some("c")), super::NOT_COMPARED);
    // One without a name goes by its folder, which is where it was found.
    assert_eq!(of(None), StartsState::Read);
}

/// An entry is held to no more rules than candidates, and that is said.
#[test]
fn the_rules_for_one_name_are_capped() {
    let of = |rules: usize| {
        let all: Vec<String> = (0..rules)
            .map(|i| format!(r#""b@{i}":"1.1.0 || 9.{i}.0""#))
            .collect();
        overridden(&format!("{{{}}}", all.join(",")), "1.1.0")
    };
    assert_eq!(LockCaps::DEFAULT.candidates, 64);
    assert_eq!(of(64), "read");
    assert_eq!(of(65), NOT_COMPARED);
}

/// One entry can be asked for by a package of the repository and by one that
/// is not, and one rule be given for some and for all.
#[test]
fn a_rule_counts_for_each_kind_of_who_asks() {
    let of = |a: &str| {
        let own = r#""dependencies":{"b":"2.0.0","a":"1"}"#;
        let lock = v3(&[
            &format!(r#""":{{{own}}}"#),
            &format!(r#""node_modules/a":{{"version":"1.2.0"{a}}}"#),
            r#""node_modules/b":{"version":"2.0.0"}"#,
        ]);
        let manifest = format!(r#"{{{own},"overrides":{{"b":"1.x"}}}}"#);
        pair(&manifest, &lock).state("package.json")
    };
    // npm refuses it: the project itself asks for another one.
    assert_eq!(of(""), NOT_COMPARED);
    assert_eq!(of(r#","dependencies":{"b":"2"}"#), NOT_COMPARED);
    // With two of them it is not worked out which one is in force.
    let twice = r#"{"a":{"b":"1.0.0"},"b":"1.0.0"}"#;
    assert_eq!(overridden(twice, "1.1.0"), NOT_COMPARED);
    assert_eq!(overridden(twice, "1.0.0"), "read");
}

/// Version 1 does not state what the project asks for, and a rule can stand
/// below such a package.
#[test]
fn an_override_below_a_direct_dependency_of_a_version_1_file_counts() {
    let of = |name: &str, spec: &str, below: &str, b: &str| {
        let a = format!(r#""{name}":{{"version":"{spec}","requires":{{"b":"^1.0.0"}}}}"#);
        let lock = format!(r#"{a},"b":{{"version":"1.1.0"}}"#);
        let asked = if spec.starts_with("npm:") {
            "npm:a@1"
        } else {
            "1"
        };
        let manifest = format!(
            r#"{{"dependencies":{{"{name}":"{asked}"}},"overrides":{{"{below}":{{"b":"{b}"}}}}}}"#
        );
        state_v1(&manifest, &lock)
    };
    assert_eq!(of("a", "1.2.0", "a", "1.0.0"), NOT_COMPARED);
    assert_eq!(of("a", "1.2.0", "a", "1.1.0"), V1_AGREES);
    assert_eq!(of("a", "1.2.0", "gone", "1.0.0"), V1_AGREES);
    // By the name it is given here, and by its own.
    for below in ["mine", "a"] {
        let got = of("mine", "npm:a@1.2.0", below, "1.0.0");
        assert_eq!(got, NOT_COMPARED, "{below}");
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

/// What a package brought along stays as it is when npm locks again, but
/// `npm ls` calls a copy invalid that is not what is asked for: npm 10.9.9 and
/// 11.21.3 do, for each kind of dependency but a peer. That one is in the folder
/// of who asks for it, and they do not look at its version there.
#[test]
fn a_copy_that_came_along_in_another_version_is_not_compared() {
    let of = |section: &str, asked: &str, copy: &str| {
        let a = format!(r#""{section}":{{"k":"{asked}"}},"bundleDependencies":["k"]"#);
        let k = format!(r#""node_modules/a/node_modules/k":{{{copy},"inBundle":true}}"#);
        bundling(&a, &[&k])
    };
    let one = r#""version":"1.0.0""#;
    for section in ["dependencies", "optionalDependencies"] {
        assert_eq!(of(section, "^1.0.0", one), "read", "{section}");
        assert_eq!(of(section, "*", one), "read", "{section}");
        assert_eq!(of(section, "^2.0.0", one), NOT_COMPARED, "{section}");
        // Such a copy has no address, and npm wants one for these.
        assert_eq!(of(section, "latest", one), NOT_COMPARED, "{section}");
        assert_eq!(of(section, "github:o/k", one), NOT_COMPARED, "{section}");
    }
    let real = r#""name":"real","version":"1.0.0""#;
    assert_eq!(of("dependencies", "npm:real@^1.0.0", real), "read");
    assert_eq!(of("dependencies", "npm:real@^2.0.0", real), NOT_COMPARED);
    for asked in ["^1.0.0", "^2.0.0", "latest"] {
        assert_eq!(of("peerDependencies", asked, one), "read", "{asked}");
    }
}

/// The same below a package with a lockfile of its own. There a copy has an
/// address, so a tag is met.
#[test]
fn a_copy_below_a_lockfile_in_another_version_is_not_compared() {
    let of = |section: &str, asked: &str| {
        let a = format!(r#""hasShrinkwrap":true,"{section}":{{"k":"{asked}"}}"#);
        let k = r#""node_modules/a/node_modules/k":{"version":"1.0.0",
            "resolved":"https://registry.example/k/-/k-1.0.0.tgz"}"#;
        bundling(&a, &[k])
    };
    assert_eq!(of("dependencies", "^1.0.0"), "read");
    assert_eq!(of("dependencies", "latest"), "read");
    assert_eq!(of("dependencies", "^2.0.0"), NOT_COMPARED);
    assert_eq!(of("peerDependencies", "^2.0.0"), "read");
    // Who asks can lie deeper than what it finds.
    let deeper = [
        r#""node_modules/a/node_modules/k":{"version":"1.0.0","peerDependencies":{"m":"^2.0.0"}}"#,
        r#""node_modules/a/node_modules/m":{"version":"1.0.0"}"#,
    ];
    let a = r#""hasShrinkwrap":true,"dependencies":{"k":"1","m":"1"}"#;
    assert_eq!(bundling(a, &deeper), NOT_COMPARED);
    // And what it finds can lie above that package.
    let a = r#""hasShrinkwrap":true,"dependencies":{"l":"^1.0.0"}"#;
    assert_eq!(bundling(a, &[]), NOT_COMPARED);
    assert_eq!(bundling(&a.replace("^1", "^2"), &[]), "read");
}

/// The state of a project that asks for `a` 1 and `l` 2, where `a` has these
/// fields and the lockfile has more in its folder.
fn bundling(a: &str, more: &[&str]) -> String {
    let own = r#"{"dependencies":{"a":"1","l":"2"}}"#;
    let own_entry = format!(r#""":{own}"#);
    let a = format!(r#""node_modules/a":{{"version":"1.2.0",{a}}}"#);
    let mut all = vec![
        &own_entry[..],
        &a,
        r#""node_modules/l":{"version":"2.0.0"}"#,
    ];
    all.extend(more);
    pair(own, &v3(&all)).state("package.json")
}

/// Next to what it brings along, a package has dependencies like any other,
/// and npm installs what they ask for. Both have to be what is asked for.
#[test]
fn what_a_package_brings_along_and_what_else_it_needs_is_compared() {
    let needs = r#""dependencies":{"k":"^1.0.0","l":"^1.0.0"},"bundleDependencies":["k"]"#;
    let k =
        |v: &str| format!(r#""node_modules/a/node_modules/k":{{"version":"{v}","inBundle":true}}"#);
    let l = r#""node_modules/a/node_modules/l":{"version":"1.0.0"}"#;
    assert_eq!(bundling(needs, &[&k("1.0.0"), l]), "read");
    assert_eq!(bundling(needs, &[&k("2.0.0"), l]), NOT_COMPARED);
    // `l` 1 is gone, and the `l` 2 of the project is there.
    assert_eq!(bundling(needs, &[&k("1.0.0")]), NOT_COMPARED);
    let list = r#""bundleDependencies":["k"]"#;
    // By its name alone.
    let named = needs.replace(list, r#""bundleDependencies":["k","l"]"#);
    let two = l.replace("1.0.0", "2.0.0");
    assert_eq!(bundling(&named, &[&k("1.0.0"), l]), "read");
    assert_eq!(bundling(&named, &[&k("1.0.0"), &two]), NOT_COMPARED);
    // Then the copy further up is not the one that it brings.
    assert_eq!(
        bundling(&named.replace("^1", "^2"), &[&k("2.0.0")]),
        MISSING
    );
    assert_eq!(bundling(needs, &[&k("1.0.0"), &two]), NOT_COMPARED);
    let unnamed = needs.replace(&format!(",{list}"), "");
    assert_eq!(bundling(&unnamed, &[&k("1.0.0"), l]), "read");
    assert_eq!(bundling(&unnamed, &[&k("2.0.0"), l]), NOT_COMPARED);
    // npm goes by a list of names and by nothing else.
    for list in ["true", r#"{"l":"1"}"#, r#""l""#, r#"["l",7]"#] {
        let odd = needs.replace(r#"["k"]"#, list);
        assert_eq!(bundling(&odd, &[&k("1.0.0")]), NOT_COMPARED, "{list}");
    }

    // The same in version 1, which only marks what came along.
    let old = |k: &str, l: &str| {
        let a = format!(
            r#""a":{{"version":"1.2.0","requires":{{"k":"^1.0.0","l":"^1.0.0"}},
                "dependencies":{{"k":{{"version":"{k}","bundled":true}}{l}}}}},
                "l":{{"version":"2.0.0"}}"#
        );
        state_v1(r#"{"dependencies":{"a":"1","l":"2"}}"#, &a)
    };
    let l = r#","l":{"version":"1.0.0"}"#;
    assert_eq!(old("1.0.0", l), V1_AGREES);
    assert_eq!(old("2.0.0", l), NOT_COMPARED);
    assert_eq!(old("1.0.0", ""), NOT_COMPARED);
}

/// A package brings along a copy of its own. If there is only one further up,
/// the lockfile lacks that copy, whatever the version of the other one is.
#[test]
fn what_a_package_brings_along_is_in_its_folder() {
    let of = |range: &str, more: &[&str]| {
        let a = format!(r#""dependencies":{{"l":"{range}"}},"bundleDependencies":["l"]"#);
        bundling(&a, more)
    };
    let l = r#""node_modules/a/node_modules/l":{"version":"2.0.0","inBundle":true}"#;
    assert_eq!(of("^2.0.0", &[l]), "read");
    assert_eq!(of("^2.0.0", &[]), MISSING);
    // `k` came with `a`, and so did what `k` had brought along.
    let a = r#""dependencies":{"k":"1"},"bundleDependencies":["k"]"#;
    let k = r#""node_modules/a/node_modules/k":{"version":"1.0.0","inBundle":true,
        "dependencies":{"l":"^2.0.0"},"bundleDependencies":["l"]}"#;
    assert_eq!(bundling(a, &[k, l]), "read");
    assert_eq!(bundling(a, &[k, &l.replace("true", "false")]), MISSING);
    assert_eq!(bundling(a, &[k]), MISSING);
    let k = k.replace(r#""inBundle":true,"#, "");
    assert_eq!(bundling(a, &[&k, l]), MISSING);

    // What the project names has the same mark, and is no copy of `h`.
    let of = |more: &[&str]| {
        let own = r#"{"dependencies":{"h":"1"},"bundleDependencies":["h"]}"#;
        let own_entry = format!(r#""":{own}"#);
        let mut all = vec![
            &own_entry[..],
            r#""node_modules/h":{"version":"1.0.0","inBundle":true,"dependencies":{"j":"^1.0.0"},
                "bundleDependencies":["j"]}"#,
            r#""node_modules/j":{"version":"1.0.0","inBundle":true}"#,
        ];
        all.extend(more);
        pair(own, &v3(&all)).state("package.json")
    };
    let j = r#""node_modules/h/node_modules/j":{"version":"1.0.0","inBundle":true}"#;
    // Then nothing leads to the other one.
    assert_eq!(of(&[j]), NOT_REACHED);
    assert_eq!(of(&[]), MISSING);
}

/// A copy that is marked in a version 1 file is held to what is asked for too.
#[test]
fn a_marked_copy_in_a_version_1_file_is_compared() {
    let of = |version: &str| {
        let b = format!(r#""dependencies":{{"b":{{"version":"{version}","bundled":true}}}}"#);
        let a = format!(r#""a":{{"version":"1.0.0","requires":{{"b":"^1"}},{b}}}"#);
        state_v1(r#"{"dependencies":{"a":"1"}}"#, &a)
    };
    assert_eq!(of("1.0.0"), V1_AGREES);
    assert_eq!(of("2.0.0"), NOT_COMPARED);
}

/// If the project brings packages along npm leaves out marks in a version 1
/// file: what is below them can have come with them.
#[test]
fn a_version_1_file_of_a_project_with_a_bundle_lacks_marks() {
    let of = |own: &str| {
        let manifest = format!(r#"{{"dependencies":{{"a":"1"}}{own}}}"#);
        let b = r#""dependencies":{"b":{"version":"2.0.0"}}"#;
        let a = format!(r#""a":{{"version":"1.0.0","requires":{{"b":"^1"}},{b}}}"#);
        state_v1(&manifest, &a)
    };
    assert_eq!(of(""), NOT_COMPARED);
    assert_eq!(of(r#","bundleDependencies":["a"]"#), NOT_COMPARED);
}

/// npm can be told to leave peers alone, and then one that is there for another
/// reason stays.
#[test]
fn a_peer_in_a_version_1_file_is_not_out_of_date() {
    let of = |section: &str| {
        let manifest = format!(r#"{{"{section}":{{"a":"^2"}}}}"#);
        state_v1(&manifest, r#""a":{"version":"1.0.0"}"#)
    };
    assert_eq!(of("dependencies"), STALE);
    assert_eq!(of("peerDependencies"), NOT_COMPARED);
}

/// Of what came along with one package a copy can lie where that package had
/// it, however deep who needs it is. What the project brings along has the
/// same mark, and then it is not known whose a mark below it is.
#[test]
fn a_copy_is_looked_for_where_the_bundle_had_it() {
    let list =
        |name: &str| format!(r#""dependencies":{{"{name}":"1"}},"bundleDependencies":["{name}"]"#);
    let mark = r#""version":"1.0.0","inBundle":true"#;
    let k = format!(
        r#""node_modules/a/node_modules/k":{{{mark},{}}}"#,
        list("m")
    );
    let m = format!(
        r#""node_modules/a/node_modules/k/node_modules/m":{{{mark},{}}}"#,
        list("j")
    );
    let j = format!(r#""node_modules/a/node_modules/j":{{{mark}}}"#);
    assert_eq!(bundling(&list("k"), &[&k, &m, &j]), "read");
    // `a` came with the project.
    let marked = format!(r#""inBundle":true,{}"#, list("k"));
    assert_eq!(bundling(&marked, &[&k, &m, &j]), MISSING);
}

/// What came along asks for something itself, and npm can add what does not
/// fit, also if that came along too.
#[test]
fn what_came_along_does_not_leave_out_what_it_needs() {
    let a = r#""dependencies":{"k":"^1.0.0"},"bundleDependencies":["k"]"#;
    let k = r#""node_modules/a/node_modules/k":{"version":"1.0.0","inBundle":true,
        "dependencies":{"l":"^1.0.0"}}"#;
    let l =
        |v: &str| format!(r#""node_modules/a/node_modules/l":{{"version":"{v}","inBundle":true}}"#);
    assert_eq!(bundling(a, &[k, &l("1.0.0")]), "read");
    assert_eq!(bundling(a, &[k, &l("2.0.0")]), NOT_COMPARED);
    assert_eq!(bundling(a, &[k]), NOT_COMPARED);
    // One that it brings along by itself.
    let k = k.replace(
        r#""inBundle":true,"#,
        r#""inBundle":true,"bundleDependencies":["l"],"#,
    );
    assert_eq!(bundling(a, &[&k, &l("1.0.0")]), "read");
    assert_eq!(bundling(a, &[&k, &l("2.0.0")]), NOT_COMPARED);
}

/// A package of the repository can name what it brings along. npm installs
/// that for it, so it has to be what is asked for.
#[test]
fn what_a_project_would_bring_along_is_compared() {
    let x = r#""name":"x","dependencies":{"a":"1"},"bundleDependencies":["a"]"#;
    let more = |b: &str| {
        [
            r#""node_modules/a":{"version":"1.0.0","dependencies":{"b":"^1.0.0"}}"#.to_string(),
            format!(r#""node_modules/b":{{"version":"{b}"}}"#),
        ]
    };
    let of = |b: &str, member: bool| {
        let more = more(b).map(|m| m.replacen("\":{", "\":{\"inBundle\":true,", 1));
        let more = more.each_ref().map(String::as_str);
        if member {
            let root = r#"{"workspaces":["p/*"]}"#;
            members_now(root, &[("x", x, x)], &more).state("p/x/package.json")
        } else {
            members_now(&format!("{{{x}}}"), &[], &more).state("package.json")
        }
    };
    for member in [false, true] {
        assert_eq!(of("1.0.0", member), "read", "{member}");
        assert_eq!(of("2.0.0", member), NOT_COMPARED, "{member}");
    }
    // What it asks for itself.
    let root = r#"{"workspaces":["p/*"]}"#;
    let a = r#""node_modules/a":{"version":"2.0.0","inBundle":true}"#;
    let got = members_now(root, &[("x", x, x)], &[a]);
    assert_eq!(got.state("p/x/package.json"), NOT_COMPARED);
}

/// npm holds no override to what came along: that has to be what is asked for.
#[test]
fn an_override_does_not_account_for_what_came_along() {
    let of = |mark: &str| {
        let lock = v3(&[
            r#""":{"dependencies":{"a":"1"}}"#,
            r#""node_modules/a":{"version":"1.2.0","dependencies":{"k":"1"},"bundleDependencies":["k"]}"#,
            r#""node_modules/a/node_modules/k":{"version":"1.0.0","inBundle":true,"dependencies":{"l":"^1.0.0"}}"#,
            &format!(r#""node_modules/a/node_modules/l":{{"version":"2.0.0"{mark}}}"#),
        ]);
        let manifest = r#"{"dependencies":{"a":"1"},"overrides":{"l":"2.0.0"}}"#;
        pair(manifest, &lock).state("package.json")
    };
    assert_eq!(of(""), "read");
    assert_eq!(of(r#","inBundle":true"#), NOT_COMPARED);
}

/// The state of a project that asks for `p0` to `p19`, each of which has its
/// own copy of `x`, with this `overrides`, and the steps that took.
fn copies(packages: usize, manifest: &str) -> (String, usize) {
    let names: Vec<String> = (0..packages).map(|i| format!(r#""p{i}":"1""#)).collect();
    let own = format!(r#""dependencies":{{{}}}"#, names.join(","));
    let mut all = vec![format!(r#""":{{{own}}}"#)];
    for i in 0..packages {
        let p = format!("node_modules/p{i}");
        all.push(format!(
            r#""{p}":{{"version":"1.0.0","dependencies":{{"x":"1"}}}}"#
        ));
        all.push(format!(r#""{p}/node_modules/x":{{"version":"1.0.{i}"}}"#));
    }
    let all: Vec<&str> = all.iter().map(String::as_str).collect();
    let manifest = format!("{{{own},{manifest}}}");
    crate::globs::STEPS.set(0);
    let got = pair(&manifest, &v3(&all)).state("package.json");
    (got, crate::globs::STEPS.get())
}

/// Each copy of a package is held to each rule for its name, so four times
/// the input could take sixteen times as long. That is counted as steps, and
/// what costs nothing is not done twice.
#[test]
fn overrides_take_steps_for_what_is_compared() {
    // Rules of one name for the packages below these, with these versions.
    let rules = |n: usize, version: &dyn Fn(usize) -> String| {
        let all: Vec<String> = (0..n)
            .map(|i| format!(r#""p{i}":{{"x":"{}"}}"#, version(i)))
            .collect();
        format!(r#""overrides":{{{}}}"#, all.join(","))
    };
    let differ = |n| rules(n, &|i| format!("1.0.0 || 1.{i}.x || 1.0.x"));
    let same = |n| rules(n, &|_| "1.0.x".to_string());
    let steps = |packages, overrides: String| {
        let (state, steps) = copies(packages, &overrides);
        assert_eq!(state, "read");
        steps
    };
    // Every rule with every copy, and nothing else that grows like that.
    let of = |n| steps(n, differ(n));
    assert!(of(40) >= 40 * 40, "{}", of(40));
    assert!(of(40) <= 2 * 40 * 40, "{}", of(40));
    // The same rule below many packages is one rule.
    let of = |n| steps(n, same(n));
    assert!(of(200) <= 5 * of(50), "{} and {}", of(200), of(50));
    // Another one that asks for the same copy asks nothing new.
    let shared = |n: usize| {
        let names: Vec<String> = (0..n).map(|i| format!(r#""p{i}":"1""#)).collect();
        let own = format!(r#""dependencies":{{{}}}"#, names.join(","));
        let p =
            |i| format!(r#""node_modules/p{i}":{{"version":"1.0.0","dependencies":{{"x":"1"}}}}"#);
        let mut all = vec![
            format!(r#""":{{{own}}}"#),
            r#""node_modules/x":{"version":"1.0.0"}"#.to_string(),
        ];
        all.extend((0..n).map(p));
        let all: Vec<&str> = all.iter().map(String::as_str).collect();
        crate::globs::STEPS.set(0);
        let got = pair(&format!("{{{own},{}}}", differ(10)), &v3(&all));
        assert_eq!(got.state("package.json"), "read");
        crate::globs::STEPS.get()
    };
    assert_eq!(shared(200), shared(20));
}

/// Once the steps are used up the overrides are not compared, and that is
/// said: a lockfile that they were never applied to is not read.
#[test]
fn overrides_that_take_too_many_steps_are_said() {
    let new = r#""overrides":{"p0":{"x":"1.0.0 || 1.0.1"},"p1":{"x":"1.0.0"}}"#;
    let good = r#""overrides":{"p0":{"x":"1.0.0 || 1.0.1"},"p1":{"x":"1.0.x"}}"#;
    let (state, all) = copies(3, good);
    assert_eq!(copies(3, new).0, NOT_COMPARED);
    assert_ne!(state, "read");
    let good = good.replace("1.0.0 || 1.0.1", "1.0.0 || 1.0.1 || 1.0.2");
    assert_eq!(copies(3, &good), ("read".to_string(), all));
    let with = |most, overrides: &str| {
        crate::globs::MOST.set(most);
        let got = copies(3, overrides).0;
        crate::globs::MOST.set(usize::MAX);
        got
    };
    assert!(all > 5);
    for most in 0..all {
        assert_eq!(with(most, new), NOT_COMPARED, "{most} of {all}");
        assert_eq!(with(most, &good), NOT_COMPARED, "{most} of {all}");
    }
    assert_eq!(with(all, &good), "read");
}

/// A rule is held to each copy of a package, and its text is read once: it
/// can be long, and so can the list of copies.
#[test]
fn the_text_of_an_override_is_read_once() {
    let of = |packages: usize, text: &str| {
        TEXTS_READ.set(0);
        let rules = format!(r#""overrides":{{"x":"{text}"}}"#);
        assert_eq!(copies(packages, &rules).0, "read");
        TEXTS_READ.get()
    };
    // The project asks for each package, and the rule is one more. What the
    // packages ask for does not count beside it.
    for text in ["1.0.x", "x"] {
        assert_eq!(of(10, text), 10 + 1, "{text}");
        assert_eq!(of(50, text), 50 + 1, "{text}");
    }
}

/// `$name` is what the project asks for under that name. If two sections have
/// it, npm looks for it in this order.
#[test]
fn a_name_in_an_override_is_looked_for_in_order() {
    let sections = [
        "devDependencies",
        "optionalDependencies",
        "dependencies",
        "peerDependencies",
    ];
    let of = |own: String| {
        let lock = v3(&[
            &format!(r#""":{{{own}}}"#),
            r#""node_modules/l":{"version":"1.1.0","dependencies":{"b":"1"}}"#,
            r#""node_modules/b":{"version":"1.0.5"}"#,
        ]);
        let manifest = format!(r#"{{{own},"overrides":{{"b":"$l"}}}}"#);
        pair(&manifest, &lock).state("package.json")
    };
    for (i, first) in sections.iter().enumerate() {
        for second in &sections[i + 1..] {
            let both = |a: &str, b: &str| {
                of(format!(
                    r#""{first}":{{"l":"{a}"}},"{second}":{{"l":"{b}"}}"#
                ))
            };
            assert_eq!(both("^1.0.0", "^1.1.0"), "read", "{first} {second}");
            assert_eq!(both("^1.1.0", "^1.0.0"), NOT_COMPARED, "{first} {second}");
            // An empty text is passed over.
            assert_eq!(both("", "^1.1.0"), NOT_COMPARED, "{first} {second}");
            assert_eq!(both("", "^1.0.0"), "read", "{first} {second}");
        }
        // With no other one, npm stops with an error.
        let alone = of(format!(r#""{first}":{{"l":""}}"#));
        assert_eq!(alone, NOT_COMPARED, "{first}");
    }
}

/// A text that many rules share is not copied for each of them, and it is
/// read once.
#[test]
fn a_long_text_that_overrides_share_takes_steps() {
    let of = |rules: usize, long: usize| {
        let blanks = " ".repeat(long);
        let all: Vec<String> = (0..rules)
            .map(|i| format!(r#""r{i}":"$l","l@{i}":"$l""#))
            .collect();
        let own = format!(r#""devDependencies":{{"l":"1{blanks}"}}"#);
        let lock = v3(&[
            &format!(r#""":{{{own}}}"#),
            r#""node_modules/l":{"version":"1.0.0"}"#,
        ]);
        let manifest = format!(r#"{{{own},"overrides":{{{}}}}}"#, all.join(","));
        crate::globs::STEPS.set(0);
        assert_eq!(pair(&manifest, &lock).state("package.json"), "read");
        crate::globs::STEPS.get()
    };
    // Once to read it, once to see that it is what the project itself has,
    // and once to hold `l` to it.
    assert_eq!(of(10, 6400) - of(10, 0), 3 * 100);
    assert_eq!(of(20, 6400) - of(10, 6400), 2 * 10);
    // The same for the name of the package below which they hold.
    let below = |long: usize| {
        let name = "q".repeat(long);
        let own = r#""dependencies":{"a":"1"}"#;
        let lock = v3(&[
            &format!(r#""":{{{own}}}"#),
            r#""node_modules/a":{"version":"1.0.0"}"#,
        ]);
        let rules: Vec<String> = (0..10).map(|i| format!(r#""a@{i}":"1""#)).collect();
        let rules = rules.join(",");
        let manifest = format!(r#"{{{own},"overrides":{{"{name}":{{{rules}}}}}}}"#);
        crate::globs::STEPS.set(0);
        assert_eq!(pair(&manifest, &lock).state("package.json"), "read");
        crate::globs::STEPS.get()
    };
    // Once, however many stand below it.
    assert_eq!(below(6401) - below(1), 100);
}

// ------------------------------------ what a lockfile has and does not say

/// Version 1 does not state peers: a package is there that a peer brought in,
/// and nothing leads to it.
#[test]
fn a_package_that_nothing_leads_to_is_said() {
    let a = r#""a":{"version":"1.2.0"}"#;
    let old = |more: &str| state_v1(r#"{"dependencies":{"a":"1"}}"#, &format!("{a}{more}"));
    assert_eq!(old(""), V1_AGREES);
    assert_eq!(old(r#","p":{"version":"1.0.0","peer":true}"#), NOT_REACHED);
    assert_eq!(old(r#","p":{"version":"1.0.0"}"#), NOT_REACHED);
    // Two that only lead to each other.
    let p = |name: &str, needs: &str| {
        format!(r#","{name}":{{"version":"1.0.0","requires":{{"{needs}":"1"}}}}"#)
    };
    assert_eq!(old(&(p("p", "q") + &p("q", "p"))), NOT_REACHED);
    // One that a package leads to, through another one.
    let a = r#""a":{"version":"1.2.0","requires":{"q":"1"}}"#;
    let reached = format!("{a}{}{}", p("q", "r"), r#","r":{"version":"1.0.0"}"#);
    assert_eq!(
        state_v1(r#"{"dependencies":{"a":"1"}}"#, &reached),
        V1_AGREES
    );
    // A module that declares nothing owns none.
    assert_eq!(state_v1("{}", a), "read");
    // What is stale is said first.
    let stale = r#"{"dependencies":{"a":"2"}}"#;
    assert_eq!(
        state_v1(stale, r#""a":{"version":"1.2.0"},"p":{"version":"1.0.0"}"#),
        STALE
    );

    // The later versions state all edges, and can have a package left over.
    let now = |version: u32, kind: &str, more: &str| {
        let own = r#"{"dependencies":{"a":"1"}}"#;
        let packages = [
            &format!(r#""":{own}"#),
            &format!(r#""node_modules/a":{{"version":"1.2.0"{kind}}}"#),
            more,
        ];
        let lock = v3(&packages).replace(":3,", &format!(":{version},"));
        pair(own, &lock).state("package.json")
    };
    let p = r#""node_modules/p":{"version":"1.0.0"}"#;
    for version in [2, 3] {
        assert_eq!(now(version, "", p), NOT_REACHED);
        for kind in ["dependencies", "optionalDependencies", "peerDependencies"] {
            let leads = format!(r#","{kind}":{{"p":"1"}}"#);
            assert_eq!(now(version, &leads, p), "read", "{kind}");
        }
    }
    // In the folder of a member it can only be the member's.
    let x = r#""name":"x","dependencies":{"a":"1"}"#;
    let a = r#""node_modules/a":{"version":"1.2.0"}"#;
    let left = r#""p/x/node_modules/p":{"version":"1.0.0"}"#;
    let got = members_now(r#"{"workspaces":["p/*"]}"#, &[("x", x, x)], &[a, left]);
    assert_eq!(got.state("p/x/package.json"), NOT_REACHED);
    assert_eq!(got.state("package.json"), "read");
}

/// What one member alone needs is reached as well.
#[test]
fn a_package_is_reached_from_every_member() {
    let root = r#"{"workspaces":["p/*"]}"#;
    let x = r#""name":"x","dependencies":{"a":"1"}"#;
    let y = r#""name":"y","devDependencies":{"b":"1"}"#;
    let more = [
        r#""node_modules/a":{"version":"1.0.0"}"#,
        r#""node_modules/b":{"version":"1.0.0"}"#,
    ];
    let got = members_now(root, &[("x", x, x), ("y", y, y)], &more);
    for m in ["p/x/package.json", "p/y/package.json"] {
        assert_eq!(got.state(m), "read");
    }
}

/// A package needs a peer, and the lockfile has none: npm was told to leave
/// peers out, and installs it once it is not.
#[test]
fn a_peer_that_nothing_meets_is_said() {
    let of = |fields: &str| {
        let own = r#"{"dependencies":{"a":"1"}}"#;
        let lock = v3(&[
            &format!(r#""":{own}"#),
            &format!(r#""node_modules/a":{{"version":"1.2.0",{fields}}}"#),
        ]);
        pair(own, &lock).state("package.json")
    };
    let peer = r#""peerDependencies":{"p":"1"}"#;
    assert_eq!(of(peer), NO_PEER);
    let meta = |optional: bool| {
        of(&format!(
            r#"{peer},"peerDependenciesMeta":{{"p":{{"optional":{optional}}}}}"#
        ))
    };
    assert_eq!(meta(false), NO_PEER);
    assert_eq!(meta(true), "read");
    // npm goes by the other one of the same name.
    assert_eq!(
        of(&format!(r#"{peer},"optionalDependencies":{{"p":"1"}}"#)),
        NO_OPTIONAL
    );
    let both = r#""peerDependencies":{"p":"1","q":"1"},"optionalDependencies":{"p":"1"}"#;
    assert_eq!(of(both), NO_PEER);
    // It does not install what a package of a registry needs for its tests.
    assert_eq!(
        of(&format!(r#"{peer},"devDependencies":{{"p":"1"}}"#)),
        NO_PEER
    );

    // A folder of the repository goes by its manifest: that can have marked
    // the peer as optional since.
    let locked = r#""peerDependencies":{"p":"1"}"#;
    let optional = format!(r#"{{{locked},"peerDependenciesMeta":{{"p":{{"optional":true}}}}}}"#);
    assert_eq!(beside(locked, &format!("{{{locked}}}")), NO_PEER);
    assert_eq!(beside(locked, &optional), "read");
}

/// Version 1 does not say which peers a package needs, so one that is missing
/// cannot be seen by a module that reaches any package.
#[test]
fn a_version_1_file_does_not_say_which_peers_are_missing() {
    let dom = r#""react-dom":{"version":"17.0.2","requires":{"scheduler":"^0.20.2"}},
        "scheduler":{"version":"0.20.2"}"#;
    let of = |section: &str| {
        let manifest = format!(r#"{{"{section}":{{"react-dom":"^17.0.0"}}}}"#);
        let got = pair(&manifest, &v1(&[dom]));
        assert_eq!(got.starts("package.json").len(), 1);
        got.state("package.json")
    };
    for section in ["dependencies", "devDependencies", "optionalDependencies"] {
        assert_eq!(of(section), V1_AGREES, "{section}");
    }
    // One that reaches nothing lacks nothing.
    assert_eq!(state_v1("{}", dom), "read");
    // The later versions say it.
    let own = r#"{"dependencies":{"a":"1"}}"#;
    assert_eq!(state_v3(own, own), "read");
}

/// A peer that is missing and a package that nothing leads to: the first
/// says that something lacks.
#[test]
fn a_missing_peer_is_said_before_a_package_that_nothing_leads_to() {
    let own = r#"{"dependencies":{"a":"1"}}"#;
    let of = |peer: &str| {
        let lock = v3(&[
            &format!(r#""":{own}"#),
            &format!(r#""node_modules/a":{{"version":"1.2.0"{peer}}}"#),
            r#""node_modules/q":{"version":"1.0.0"}"#,
        ]);
        pair(own, &lock).state("package.json")
    };
    assert_eq!(of(""), NOT_REACHED);
    assert_eq!(of(r#","peerDependencies":{"p":"1"}"#), NO_PEER);
}

/// The states of two members `x` and `y`, which need `a` and `b`, where the
/// lockfile has these fields of `b` and more.
fn beside_a_gap(b: &str, more: &[&str]) -> [String; 2] {
    let x = r#""name":"x","dependencies":{"a":"1"}"#;
    let y = r#""name":"y","dependencies":{"b":"1"}"#;
    let b = format!(r#""node_modules/b":{{"version":"1.0.0"{b}}}"#);
    let mut all = vec![r#""node_modules/a":{"version":"1.0.0"}"#, &b];
    all.extend(more);
    let got = members_now(
        r#"{"workspaces":["p/*"]}"#,
        &[("x", x, x), ("y", y, y)],
        &all,
    );
    [got.state("p/x/package.json"), got.state("p/y/package.json")]
}

/// A package needs one that the lockfile does not have, or not in a form that
/// is read. Whoever reaches it lacks that, and npm refuses the file for all.
#[test]
fn who_reaches_a_gap_is_partial() {
    let gap = [NOT_COMPARED, MISSING];
    let needs = r#","dependencies":{"c":"1"}"#;
    let c = r#""node_modules/c":{"version":"1.0.0"}"#;
    assert_eq!(beside_a_gap(needs, &[c]), ["read", "read"]);
    assert_eq!(beside_a_gap(needs, &[]), gap);
    // Through another one.
    let through = r#""node_modules/c":{"version":"1.0.0","dependencies":{"d":"1"}}"#;
    assert_eq!(beside_a_gap(needs, &[through]), gap);
    // The entry is there and cannot be read, or leads nowhere.
    for broken in [
        r#""node_modules/c":7"#,
        r#""node_modules/c":{"version":"a b"}"#,
        r#""node_modules/c":{"resolved":"gone","link":true}"#,
    ] {
        assert_eq!(beside_a_gap(needs, &[broken]), gap, "{broken}");
    }
    // What it needs cannot be read.
    for broken in [
        r#","dependencies":7"#,
        r#","dependencies":{"c":7}"#,
        r#","peerDependenciesMeta":7"#,
        r#","peerDependenciesMeta":{"c":7}"#,
    ] {
        assert_eq!(beside_a_gap(broken, &[]), gap, "{broken}");
    }
    // One that need not be installed. That it has no entry is said.
    let optional = r#","optionalDependencies":{"c":"1"}"#;
    assert_eq!(beside_a_gap(optional, &[]), [NOT_COMPARED, NO_OPTIONAL]);
    // Of what is skipped here it is not known who needs it.
    let nowhere = r#""a//c":{"version":"1.0.0"}"#;
    assert_eq!(beside_a_gap("", &[nowhere]), [NOT_COMPARED; 2]);
    let twice = r#""node_modules/b":{"version":"1.0.0"}"#;
    assert_eq!(beside_a_gap(needs, &[twice]), [NOT_COMPARED; 2]);

    // The same in version 1, where it comes before the peers.
    let own = r#"{"dependencies":{"a":"1"}}"#;
    let a = r#""a":{"version":"1.2.0","requires":{"c":"1"}}"#;
    assert_eq!(state_v1(own, a), MISSING);
    let with_c = format!(r#"{a},"c":{{"version":"1.0.0"}}"#);
    assert_eq!(state_v1(own, &with_c), V1_AGREES);
    let inner = r#""a":{"version":"1.2.0","dependencies":7}"#;
    assert_eq!(state_v1(own, inner), NOT_COMPARED);
}

/// npm lists an optional dependency also where it cannot be installed. One
/// that has no entry was lost: who reaches it has a list that is not whole.
/// An optional peer is not installed, so it is not missing.
#[test]
fn who_reaches_an_optional_dependency_without_an_entry_is_partial() {
    let lost = [NOT_COMPARED, NO_OPTIONAL];
    let one = r#""node_modules/w1":{"version":"1.0.0","optional":true}"#;
    let two = r#""node_modules/w2":{"version":"1.0.0","optional":true}"#;
    let needs = r#","optionalDependencies":{"w1":"1.0.0","w2":"1.0.0"}"#;
    assert_eq!(beside_a_gap(needs, &[one, two]), ["read", "read"]);
    assert_eq!(beside_a_gap(needs, &[one]), lost);
    assert_eq!(beside_a_gap(needs, &[]), lost);
    // Through another one.
    let c = r#""node_modules/c":{"version":"1.0.0","optionalDependencies":{"w1":"1.0.0"}}"#;
    let through = r#","dependencies":{"c":"1"}"#;
    assert_eq!(beside_a_gap(through, &[c]), lost);
    assert_eq!(beside_a_gap(through, &[c, one]), ["read", "read"]);
    // npm lists it in both sections.
    let both = r#","dependencies":{"w1":"1"},"optionalDependencies":{"w1":"1"}"#;
    assert_eq!(beside_a_gap(both, &[]), lost);
    let peer = r#","peerDependencies":{"w1":"1"},"peerDependenciesMeta":{"w1":{"optional":true}}"#;
    assert_eq!(beside_a_gap(peer, &[]), ["read", "read"]);
    // The entries that are there are still shown, and nothing else is lost.
    let own = r#"{"dependencies":{"a":"1"}}"#;
    let a = r#""node_modules/a":{"version":"1.2.0","optionalDependencies":{"w1":"1"}}"#;
    let got = pair(own, &v3(&[&format!(r#""":{own}"#), a]));
    assert_eq!(got.state("package.json"), NO_OPTIONAL);
    assert_eq!(got.starts("package.json"), ["@ Own"]);
    assert_eq!(got.0.locks[0].status, crate::facts::locks::LockStatus::READ);
}

/// What says more about the list is said first.
#[test]
fn a_lost_optional_dependency_hides_no_other_reason() {
    let of = |declared: &str, a: &str, more: &[&str]| {
        let own = r#"{"dependencies":{"a":"1"}}"#;
        let own_entry = format!(r#""":{own}"#);
        let a = format!(
            r#""node_modules/a":{{"version":"1.2.0","optionalDependencies":{{"w":"1"}}{a}}}"#
        );
        let mut all = vec![&own_entry[..], &a];
        all.extend(more);
        pair(declared, &v3(&all)).state("package.json")
    };
    let own = r#"{"dependencies":{"a":"1"}}"#;
    let left = r#""node_modules/q":{"version":"1.0.0"}"#;
    let c = r#""node_modules/c":{"version":"2.0.0"}"#;
    assert_eq!(of(own, "", &[]), NO_OPTIONAL);
    assert_eq!(of(r#"{"dependencies":{"a":"2"}}"#, "", &[]), STALE);
    let peer = r#","peerDependencies":{"c":"1"}"#;
    assert_eq!(of(own, peer, &[c]), NOT_COMPARED);
    assert_eq!(of(own, r#","dependencies":{"c":"1"}"#, &[]), MISSING);
    assert_eq!(of(own, peer, &[]), NO_PEER);
    assert_eq!(of(own, "", &[left]), NOT_REACHED);
}

/// One package needs another one that is missing, and a peer that is missing:
/// the first is needed whatever npm was told.
#[test]
fn a_missing_package_is_said_before_a_missing_peer() {
    let peer = r#","peerDependencies":{"p":"1"}"#;
    assert_eq!(beside_a_gap(peer, &[]), [NO_PEER; 2]);
    let both = format!(r#"{peer},"dependencies":{{"c":"1"}}"#);
    assert_eq!(beside_a_gap(&both, &[]), [NO_PEER, MISSING]);
}

/// A version 1 file starts at each direct dependency, and a gap behind any of
/// them counts, wherever it stands among them.
#[test]
fn a_gap_behind_any_start_counts() {
    let own = r#"{"dependencies":{"a":"1","b":"1","c":"1"}}"#;
    let of = |gap: &str| {
        let all = ["a", "b", "c"].map(|name| {
            let needs = match name == gap {
                true => r#","requires":{"gone":"1"}"#,
                false => "",
            };
            format!(r#""{name}":{{"version":"1.0.0"{needs}}}"#)
        });
        let got = pair(own, &v1(&all.each_ref().map(String::as_str)));
        assert_eq!(got.starts("package.json").len(), 3);
        got.state("package.json")
    };
    assert_eq!(of("none"), V1_AGREES);
    for gap in ["a", "b", "c"] {
        assert_eq!(of(gap), MISSING, "{gap}");
    }
}

/// The walk to a package stops at a number of levels. What it would have
/// found is not known, so that is a gap, also for one that need not be there.
#[test]
fn a_walk_that_is_too_deep_is_a_gap() {
    let of = |levels: usize, section: &str| {
        let own = r#"{"dependencies":{"d":"1"}}"#;
        let mut all = vec![
            format!(r#""":{own}"#),
            r#""node_modules/x":{"version":"1.0.0"}"#.to_string(),
        ];
        let mut key = String::from("node_modules/d");
        for level in 1..=levels {
            let needs = match level == levels {
                true => format!(r#""{section}":{{"x":"1"}}"#),
                false => r#""dependencies":{"d":"1"}"#.to_string(),
            };
            all.push(format!(r#""{key}":{{"version":"1.0.0",{needs}}}"#));
            key.push_str("/node_modules/d");
        }
        // The project leads to the first of them, and `x` is reached too.
        let own = r#"{"dependencies":{"d":"1","x":"1"}}"#;
        all[0] = format!(r#""":{own}"#);
        let all: Vec<&str> = all.iter().map(String::as_str).collect();
        pair(own, &v3(&all)).state("package.json")
    };
    let cap = LockCaps::DEFAULT.walk_levels;
    for section in ["dependencies", "optionalDependencies", "peerDependencies"] {
        assert_eq!(of(cap, section), "read", "{section}");
        assert_eq!(of(cap + 1, section), MISSING, "{section}");
    }
}

/// The folder right above the project is outside of it, as one beside it is.
#[test]
fn the_folder_above_the_project_is_outside_of_it() {
    let of = |fields: &str| {
        let lock = v3(&[
            r#""":{"dependencies":{"up":"file:.."}}"#,
            &format!(r#""..":{{{fields}}}"#),
            r#""node_modules/up":{"resolved":"..","link":true}"#,
        ]);
        join(&[
            ("app/package.json", r#"{"dependencies":{"up":"file:.."}}"#),
            ("app/package-lock.json", &lock),
            ("package.json", &format!("{{{fields}}}")),
        ])
        .state("app/package.json")
    };
    assert_eq!(of(""), "read");
    assert_eq!(of(r#""devDependencies":{"t":"1"}"#), MISSING);
    assert_eq!(of(r#""dependencies":{"t":"1"}"#), MISSING);
    assert_eq!(of(r#""optionalDependencies":{"t":"1"}"#), MISSING);
}

/// An entry that no module reaches can have a gap. The edges are partial
/// then, and it is still said that nothing leads to it.
#[test]
fn a_package_that_nothing_leads_to_is_said_beside_a_gap() {
    let p = r#""node_modules/p":{"version":"1.0.0","dependencies":{"gone":"1"}}"#;
    let got = beside_a_gap("", &[p]);
    assert_eq!(got, [NOT_REACHED, NOT_REACHED]);
}

/// A lockfile that does not say what its packages need, or has too many
/// edges to keep them.
#[test]
fn without_edges_nothing_is_compared() {
    let own = r#"{"dependencies":{"a":"1"}}"#;
    let ancient = r#"{"lockfileVersion":1,"dependencies":{"a":{"version":"1.2.0"}}}"#;
    assert_eq!(pair(own, ancient).state("package.json"), NOT_COMPARED);
    assert_eq!(pair("{}", ancient).state("package.json"), "read");
    let file = SourceFile {
        path: "package-lock.json".into(),
        blob_oid: "b1".into(),
        kind: crate::parser::FileKind::Lockfile,
        bytes: v3(&[
            &format!(r#""":{own}"#),
            r#""node_modules/a":{"version":"1.2.0"}"#,
        ])
        .into_bytes(),
    };
    let state = |edges| {
        let caps = LockCaps {
            edges,
            ..LockCaps::DEFAULT
        };
        let asks = Declared {
            kind: EdgeKind::Normal,
            name: "a",
            spec: "1",
            optional_peer: false,
        };
        alone(&file, project(vec![asks]), &caps).modules[0].state
    };
    assert_eq!(state(1), StartsState::Read);
    assert_eq!(state(0), super::NOT_COMPARED);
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

/// One glob names the package, and another one of the same workspace may
/// leave it out.
#[test]
fn a_workspace_that_names_a_package_can_leave_it_in_doubt() {
    let of = |more: &str| {
        let root = format!(r#"{{"workspaces":["p/*"{more}]}}"#);
        let x = r#"{"name":"x","dependencies":{"a":"1"}}"#;
        let lock = v3(&[
            &format!(r#""":{root}"#),
            r#""node_modules/a":{"version":"1.2.0"}"#,
            r#""node_modules/x":{"resolved":"p/x","link":true}"#,
            r#""p/x":{"dependencies":{"a":"1"}}"#,
        ]);
        join(&[
            ("package.json", &root),
            ("package-lock.json", &lock),
            ("p/x/package.json", x),
        ])
        .state("p/x/package.json")
    };
    assert_eq!(of(""), "read");
    assert_eq!(of(r#","!p/{x,y}""#), NOT_COMPARED);
}

/// The rows and the lockfile go by the same workspace. Where a pattern has a
/// form that the tools do not read alike, the package may be no member, so
/// the lockfile is not compared for it.
#[test]
fn a_member_by_a_form_that_the_tools_do_not_share_is_not_compared() {
    let of = |glob: &str| {
        let root = format!(r#"{{"packageManager":"npm@11.0.0","workspaces":["{glob}"]}}"#);
        let x = r#"{"name":"x","dependencies":{"a":"1"}}"#;
        let lock = v3(&[
            &format!(r#""":{root}"#),
            r#""node_modules/a":{"version":"1.2.0"}"#,
            r#""node_modules/x":{"resolved":"p/x","link":true}"#,
            r#""p/x":{"dependencies":{"a":"1"}}"#,
        ]);
        let got = join(&[
            ("package.json", &root),
            ("package-lock.json", &lock),
            ("p/x/package.json", x),
        ]);
        assert_eq!(got.lockfile("p/x/package.json"), "package-lock.json");
        got.state("p/x/package.json")
    };
    assert_eq!(of("p/*"), "read");
    assert_eq!(of("!!p/*"), "read");
    assert_eq!(of("p/*/package.json"), NOT_COMPARED);
    assert_eq!(of("/p/*"), NOT_COMPARED);
}

/// Of two workspaces that may name a package it is the nearer one that is in
/// doubt for it: npm looks from the package upwards.
#[test]
fn the_nearest_workspace_in_doubt_is_the_one_that_is_told() {
    let lock = v3(&[
        r#""":{"dependencies":{"a":"1"}}"#,
        r#""node_modules/a":{"version":"1.2.0"}"#,
    ]);
    let inner = r#"{"workspaces":["p/{a,b}"],"dependencies":{"a":"1"}}"#;
    let got = join(&[
        ("package.json", r#"{"workspaces":["in/p/{a,b}"]}"#),
        ("in/package.json", inner),
        ("in/package-lock.json", &lock),
        ("in/p/a/package.json", r#"{"dependencies":{"a":"1"}}"#),
        ("in/p/a/package-lock.json", &lock),
    ]);
    assert_eq!(got.state("in/package.json"), NOT_COMPARED);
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
            symlinks: &[],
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

// ------------------------------------- what versions of npm do not agree on

/// The state of a project that asks for `f` and `c`, which it has in this
/// version. `f` brings in `a`, which has the optional peer `c` ^2, and below `f`
/// there is this `c`.
fn below_f(above: &str, c: &str, more: &str) -> String {
    let own = r#"{"dependencies":{"c":"*","f":"1"}}"#;
    let lock = v3(&[
        &format!(r#""":{own}"#),
        &format!(r#""node_modules/c":{{"version":"{above}"}}"#),
        &format!(r#""node_modules/f":{{"version":"1.0.0","dependencies":{{"a":"1"{more}}}}}"#),
        r#""node_modules/f/node_modules/a":{"version":"1.0.0","peerDependencies":{"c":"^2"},
            "peerDependenciesMeta":{"c":{"optional":true}}}"#,
        &format!(r#""node_modules/f/node_modules/c":{{{c}}}"#),
    ]);
    pair(own, &lock).state("package.json")
}

/// npm 11 takes a copy away that is there for an optional peer alone, and
/// npm 10 keeps it.
#[test]
fn a_copy_for_an_optional_peer_is_not_compared() {
    let two = r#""version":"2.0.0""#;
    let marked = r#""version":"2.0.0","extraneous":true"#;
    assert_eq!(below_f("1.0.0", two, ""), NOT_COMPARED);
    assert_eq!(below_f("1.0.0", marked, ""), NOT_COMPARED);
    assert_eq!(below_f("2.0.0", two, ""), NOT_COMPARED);
    // Something else needs it.
    let needed = r#","c":"2""#;
    assert_eq!(below_f("1.0.0", two, needed), "read");
    assert_eq!(below_f("2.0.0", two, needed), "read");
    // But npm marked it as one that nothing needs.
    assert_eq!(below_f("1.0.0", marked, needed), NOT_COMPARED);
    // `a` asks for it like for any other package.
    let of = |section: &str| {
        let own = r#"{"dependencies":{"c":"1","a":"1"}}"#;
        let lock = v3(&[
            &format!(r#""":{own}"#),
            r#""node_modules/c":{"version":"1.0.0"}"#,
            &format!(
                r#""node_modules/a":{{"version":"1.0.0",{section}"peerDependencies":{{"c":"^2"}},
                    "peerDependenciesMeta":{{"c":{{"optional":true}}}}}}"#
            ),
            r#""node_modules/a/node_modules/c":{"version":"2.0.0"}"#,
        ]);
        pair(own, &lock).state("package.json")
    };
    assert_eq!(of(r#""dependencies":{"c":"^2"},"#), "read");
    assert_eq!(of(""), NOT_COMPARED);
}

/// `fdir` has the optional peer `picomatch`, and `tinyglobby` beside it needs
/// the same copy. Both npm 10 and npm 11 write this and keep it.
#[test]
fn a_copy_that_another_package_needs_too_is_read() {
    let own = r#"{"dependencies":{"micromatch":"^4","tinyglobby":"^0.2"}}"#;
    let peer = r#""peerDependencies":{"picomatch":"^3 || ^4"}"#;
    let optional = r#""peerDependenciesMeta":{"picomatch":{"optional":true}}"#;
    let of = |tinyglobby: &str, more: &str| {
        let lock = v3(&[
            &format!(r#""":{own}"#),
            r#""node_modules/micromatch":{"version":"4.0.8","dependencies":{"picomatch":"^2.3.1"}}"#,
            r#""node_modules/picomatch":{"version":"2.3.2"}"#,
            &format!(r#""node_modules/tinyglobby":{{"version":"0.2.17",{tinyglobby}}}"#),
            &format!(
                r#""node_modules/tinyglobby/node_modules/fdir":{{"version":"6.5.0",{peer},{optional}}}"#
            ),
            &format!(r#""node_modules/tinyglobby/node_modules/more":{{"version":"1.0.0"{more}}}"#),
            r#""node_modules/tinyglobby/node_modules/picomatch":{"version":"4.0.7"}"#,
        ]);
        pair(own, &lock).state("package.json")
    };
    let needs = r#""dependencies":{"fdir":"^6.5.0","more":"1","picomatch":"^4.0.4"}"#;
    assert_eq!(of(needs, ""), "read");
    let without = r#""dependencies":{"fdir":"^6.5.0","more":"1"}"#;
    let if_it_can = format!(r#"{without},"optionalDependencies":{{"picomatch":"^4"}}"#);
    assert_eq!(of(&if_it_can, ""), "read");
    // A peer that has to be there, of another package beside it.
    assert_eq!(of(without, &format!(",{peer}")), "read");
    // Only optional peers are left.
    assert_eq!(of(without, ""), NOT_COMPARED);
    assert_eq!(of(without, &format!(",{peer},{optional}")), NOT_COMPARED);
}

/// What a member needs is needed, whatever the project itself asks for.
#[test]
fn a_copy_that_a_member_needs_too_is_read() {
    let of = |asks: &str| {
        let root = r#"{"workspaces":["p/*"]}"#;
        let m = format!(r#""name":"m","dependencies":{{"a":"1"{asks}}}"#);
        let a = r#""node_modules/a":{"version":"1.0.0","peerDependencies":{"c":"^2"},
            "peerDependenciesMeta":{"c":{"optional":true}}}"#;
        let c = r#""node_modules/c":{"version":"2.0.0"}"#;
        members_now(root, &[("m", &m, &m)], &[a, c]).state("p/m/package.json")
    };
    assert_eq!(of(r#","c":"2""#), "read");
    assert_eq!(of(""), NOT_COMPARED);
}

/// The state of a project that asks for `f` and has `c`, `d` and `e` 1 at the
/// top. `f` brings in `a`, which has the optional peer `c` ^2. Below `f` there
/// are `c`, `d` and `e` 2, with these fields.
fn held_below_f(f: &str, [c, d, e]: [&str; 3]) -> String {
    let own = r#"{"dependencies":{"c":"1","d":"1","e":"1","f":"1"}}"#;
    let below = |name: &str, fields: &str| {
        format!(r#""node_modules/f/node_modules/{name}":{{"version":"2.0.0"{fields}}}"#)
    };
    let lock = v3(&[
        &format!(r#""":{own}"#),
        r#""node_modules/c":{"version":"1.0.0"}"#,
        r#""node_modules/d":{"version":"1.0.0"}"#,
        r#""node_modules/e":{"version":"1.0.0"}"#,
        &format!(r#""node_modules/f":{{"version":"1.0.0","dependencies":{{"a":"1"{f}}}}}"#),
        r#""node_modules/f/node_modules/a":{"version":"1.0.0","peerDependencies":{"c":"^2"},
            "peerDependenciesMeta":{"c":{"optional":true}}}"#,
        &below("c", c),
        &below("d", d),
        &below("e", e),
    ]);
    pair(own, &lock).state("package.json")
}

/// Who needs a copy counts only if it is needed itself: `c` is there for an
/// optional peer, and all that it brings in goes with it.
#[test]
fn a_copy_for_a_package_that_an_optional_peer_holds_is_not_compared() {
    let needs = |name: &str| format!(r#","dependencies":{{"{name}":"^2"}}"#);
    let (d, e) = (needs("d"), needs("e"));
    assert_eq!(held_below_f("", [&d, &e, ""]), NOT_COMPARED);
    // One of them is needed, but not the first.
    assert_eq!(held_below_f(r#","d":"2""#, [&d, &e, ""]), NOT_COMPARED);
    assert_eq!(held_below_f(r#","c":"2""#, [&d, &e, ""]), "read");
    // `d` has an optional peer too, which `c` alone needs.
    let peer = r#","peerDependencies":{"e":"^2"},"peerDependenciesMeta":{"e":{"optional":true}}"#;
    let both = r#","dependencies":{"d":"^2","e":"^2"}"#;
    assert_eq!(held_below_f(r#","d":"2""#, [both, peer, ""]), NOT_COMPARED);
    assert_eq!(held_below_f(r#","c":"2""#, [both, peer, ""]), "read");
}

/// Packages that need each other in a circle hold none of them.
#[test]
fn a_circle_that_an_optional_peer_holds_is_not_compared() {
    let needs = |name: &str| format!(r#","dependencies":{{"{name}":"^2"}}"#);
    let circle = [&*needs("d"), &*needs("e"), &*needs("c")];
    assert_eq!(held_below_f("", circle), NOT_COMPARED);
    // The way into it can be at any of them.
    for name in ["c", "d", "e"] {
        let into = format!(r#","{name}":"2""#);
        assert_eq!(held_below_f(&into, circle), "read", "{name}");
    }
}

/// npm finds no peer in the folder of the package that asks for it. An install
/// with `--legacy-peer-deps` can put one there, and without that npm refuses it
/// or installs others, also for modules that do not reach it.
#[test]
fn a_peer_in_the_folder_of_who_asks_for_it_is_not_compared() {
    let of = |fields: &str, below: &str| {
        let root = r#"{"workspaces":["p/*"]}"#;
        let m = r#""name":"m","dependencies":{"c":"1","x":"1"}"#;
        let n = r#""name":"n","dependencies":{"c":"1"}"#;
        let x = format!(r#""node_modules/x":{{"version":"1.0.0",{fields}}}"#);
        let c = format!(r#""node_modules/x/node_modules/{below}c":{{"version":"2.0.0"}}"#);
        let y = r#""node_modules/x/node_modules/y":{"version":"1.0.0","dependencies":{"c":"^2"},
            "peerDependencies":{"c":"^2"}}"#;
        let more = [r#""node_modules/c":{"version":"1.0.0"}"#, &x, y, &c];
        let got = members_now(root, &[("m", m, m), ("n", n, n)], &more);
        ["m", "n"].map(|d| got.state(&format!("p/{d}/package.json")))
    };
    let y = r#""dependencies":{"y":"1"}"#;
    let peer = r#""peerDependencies":{"c":"^2"}"#;
    let optional = r#""peerDependenciesMeta":{"c":{"optional":true}}"#;
    assert_eq!(of(&format!("{y},{peer}"), ""), [NOT_COMPARED; 2]);
    assert_eq!(of(&format!("{y},{peer},{optional}"), ""), [NOT_COMPARED; 2]);
    // It is there for `y`, or `x` needs it like any other package.
    assert_eq!(of(y, ""), ["read"; 2]);
    let both = r#""dependencies":{"c":"^2","y":"1"}"#;
    assert_eq!(of(&format!("{both},{peer}"), ""), ["read"; 2]);
    // In the folder of `y`, which has both.
    assert_eq!(of(y, "y/node_modules/"), ["read"; 2]);
    // npm takes what came along as it is.
    let bundle = r#""bundleDependencies":["c"]"#;
    assert_eq!(of(&format!("{y},{peer},{bundle}"), ""), ["read"; 2]);
}

/// The project and its members have their peers in their own folders.
#[test]
fn a_peer_in_the_folder_of_a_member_is_read() {
    let root = r#"{"workspaces":["p/*"],"peerDependencies":{"c":"1"}}"#;
    let m = r#""name":"m","peerDependencies":{"c":"2"}"#;
    let one = r#""node_modules/c":{"version":"1.0.0"}"#;
    let two = r#""p/m/node_modules/c":{"version":"2.0.0"}"#;
    let got = members_now(root, &[("m", m, m)], &[one, two]);
    assert_eq!(got.state("package.json"), "read");
    assert_eq!(got.state("p/m/package.json"), "read");
}

/// A folder of the repository is needed only if the project or a member needs
/// it. npm 11 takes one away that is there for an optional peer alone.
#[test]
fn a_folder_for_an_optional_peer_is_not_compared() {
    let of = |asks: &str| {
        let own = format!(r#"{{"dependencies":{{"b":"1"}},{asks}}}"#);
        let lib = r#"{"name":"lib","version":"1.0.0","dependencies":{"a":"1"}}"#;
        let lock = v3(&[
            &format!(r#""":{own}"#),
            &format!(r#""lib":{lib}"#),
            r#""node_modules/a":{"version":"1.0.0"}"#,
            r#""node_modules/b":{"version":"1.0.0"}"#,
            r#""node_modules/lib":{"resolved":"lib","link":true}"#,
        ]);
        join(&[
            ("package.json", &own),
            ("package-lock.json", &lock),
            ("lib/package.json", lib),
        ])
        .state("package.json")
    };
    let lib = r#"{"lib":"file:./lib"}"#;
    assert_eq!(of(&format!(r#""devDependencies":{lib}"#)), "read");
    let optional = r#""peerDependenciesMeta":{"lib":{"optional":true}}"#;
    let peer = format!(r#""peerDependencies":{lib},{optional}"#);
    assert_eq!(of(&peer), NOT_COMPARED);
}

/// An entry that npm marked as one that nothing needs can go the next time.
#[test]
fn who_reaches_an_entry_marked_as_extraneous_is_not_compared() {
    let of = |mark: &str| {
        let root = r#"{"workspaces":["p/*"]}"#;
        let x = r#""name":"x","dependencies":{"a":"1"}"#;
        let y = r#""name":"y","dependencies":{"b":"1"}"#;
        let a = format!(r#""node_modules/a":{{"version":"1.0.0"{mark}}}"#);
        let b = r#""node_modules/b":{"version":"1.0.0"}"#;
        let got = members_now(root, &[("x", x, x), ("y", y, y)], &[&a, b]);
        ["x", "y"].map(|m| got.state(&format!("p/{m}/package.json")))
    };
    assert_eq!(of(""), ["read", "read"]);
    assert_eq!(of(r#","extraneous":false"#), ["read", "read"]);
    assert_eq!(of(r#","extraneous":true"#), [NOT_COMPARED, "read"]);
}

/// An optional peer that is not there comes in once another package brings it.
#[test]
fn an_optional_peer_that_another_package_can_bring_is_said() {
    let of = |asks: &str| {
        let root = r#"{"workspaces":["p/*"],"dependencies":{"a":"1"}}"#;
        let m = r#""name":"m","peerDependencies":{"c":"1"},
            "peerDependenciesMeta":{"c":{"optional":true}}"#;
        let a = format!(r#""node_modules/a":{{"version":"1.0.0",{asks}}}"#);
        members_now(root, &[("m", m, m)], &[&a]).state("p/m/package.json")
    };
    assert_eq!(of(r#""optionalDependencies":{"c":"1"}"#), NO_PEER);
    assert_eq!(of(r#""peerDependencies":{"c":"1"}"#), NO_PEER);
    // None that has to be there: npm leaves it out.
    let optional = r#""peerDependencies":{"c":"1"},"peerDependenciesMeta":{"c":{"optional":true}}"#;
    assert_eq!(of(optional), "read");
    // npm 11 refuses the lockfile for want of `d`, whoever needs that.
    assert_eq!(of(r#""optionalDependencies":{"d":"1"}"#), NOT_COMPARED);
}

/// npm refuses an override that is not the text that the project itself has
/// for the package, also if one version meets both.
#[test]
fn an_override_of_a_direct_dependency_by_another_text_is_not_compared() {
    let of = |section: &str, overrides: &str| {
        let own = format!(r#""{section}":{{"a":"1.0.0"}}"#);
        let lock = v3(&[
            &format!(r#""":{{{own}}}"#),
            r#""node_modules/a":{"version":"1.0.0"}"#,
        ]);
        let manifest = format!(r#"{{{own},"overrides":{{{overrides}}}}}"#);
        pair(&manifest, &lock).state("package.json")
    };
    for section in ["dependencies", "devDependencies", "optionalDependencies"] {
        for (overrides, state) in [
            (r#""a":"^1.0.0""#, NOT_COMPARED),
            (r#""a@1":"^1.0.0""#, NOT_COMPARED),
            (r#""a":{".":"^1.0.0","b":"1"}"#, NOT_COMPARED),
            (r#""a":"1.0.0""#, "read"),
            (r#""a":"$a""#, "read"),
            (r#""a":"*""#, "read"),
            // It is for what is below another package.
            (r#""c":{"a":"^1.0.0"}"#, "read"),
        ] {
            assert_eq!(of(section, overrides), state, "{section} {overrides}");
        }
    }
    // The same for a member, and for a rule below it.
    let of = |overrides: &str| {
        let root = r#"{"workspaces":["p/*"]}"#;
        let x = r#""name":"x","dependencies":{"a":"1.0.0"}"#;
        let a = r#""node_modules/a":{"version":"1.0.0"}"#;
        let now = root.replace("]}", &format!(r#"],"overrides":{{{overrides}}}}}"#));
        let lock = v3(&[
            &format!(r#""":{root}"#),
            r#""node_modules/x":{"resolved":"p/x","link":true}"#,
            &format!(r#""p/x":{{{x}}}"#),
            a,
        ]);
        join(&[
            ("package.json", &now),
            ("package-lock.json", &lock),
            ("p/x/package.json", &format!("{{{x}}}")),
        ])
        .state("p/x/package.json")
    };
    assert_eq!(of(r#""a":"^1.0.0""#), NOT_COMPARED);
    assert_eq!(of(r#""x":{"a":"^1.0.0"}"#), NOT_COMPARED);
    assert_eq!(of(r#""a":"1.0.0""#), "read");
    assert_eq!(of(r#""y":{"a":"^1.0.0"}"#), "read");
    // One of the two has that text, and the other one has not.
    let members = |root: &str, x: &str| {
        let root = format!(r#"{{"workspaces":["p/*"],"dependencies":{{"a":"{root}"}}}}"#);
        let x = format!(r#""name":"x","dependencies":{{"a":"{x}"}}"#);
        let lock = v3(&[
            &format!(r#""":{root}"#),
            r#""node_modules/x":{"resolved":"p/x","link":true}"#,
            &format!(r#""p/x":{{{x}}}"#),
            r#""node_modules/a":{"version":"1.0.0"}"#,
        ]);
        let now = root.replace("}}", r#"},"overrides":{"a":"^1.0.0"}}"#);
        join(&[
            ("package.json", &now),
            ("package-lock.json", &lock),
            ("p/x/package.json", &format!("{{{x}}}")),
        ])
        .state("p/x/package.json")
    };
    assert_eq!(members("^1.0.0", "^1.0.0"), "read");
    assert_eq!(members("^1.0.0", "1.0.0"), NOT_COMPARED);
    assert_eq!(members("1.0.0", "^1.0.0"), NOT_COMPARED);
    // The project asks for the member itself, by its folder.
    assert_eq!(of(r#""x":"1.0.0""#), NOT_COMPARED);
    assert_eq!(of(r#""x":"*""#), "read");
}

/// npm 10 passes no override on to what is installed in the folder of a member,
/// and calls what follows one there invalid.
#[test]
fn an_override_below_the_folder_of_a_member_is_not_compared() {
    let of = |folder: &str, asked: &str| {
        let root = r#"{"workspaces":["p/*"],"overrides":{"x":"2.0.0"}}"#;
        let m = r#""name":"m","dependencies":{"a":"1"}"#;
        let a = format!(r#"{{"version":"1.0.0","dependencies":{{"x":"{asked}"}}}}"#);
        let a = format!(r#""{folder}node_modules/a":{a}"#);
        let x = r#""node_modules/x":{"version":"2.0.0"}"#;
        members_now(root, &[("m", m, m)], &[&a, x]).state("p/m/package.json")
    };
    assert_eq!(of("", "^1"), "read");
    assert_eq!(of("p/m/", "^1"), NOT_COMPARED);
    assert_eq!(of("p/m/", "^2"), "read");
}

/// A text of the same length is another one all the same: npm refuses it.
#[test]
fn an_override_of_the_same_length_is_another_text() {
    let own = r#""dependencies":{"a":"^1.0.0"}"#;
    let a = r#""node_modules/a":{"version":"1.2.0"}"#;
    let lock = v3(&[&format!(r#""":{{{own}}}"#), a]);
    let of = |text: &str| {
        let now = format!(r#"{{{own},"overrides":{{"a":"{text}"}}}}"#);
        pair(&now, &lock).state("package.json")
    };
    assert_eq!(of("^1.0.0"), "read");
    assert_eq!(of("^1.2.0"), NOT_COMPARED);
}

/// The project asks for its members by their names, but not for itself, and for
/// a folder by the name that it gives it. npm keeps a lockfile that follows an
/// override for a package that is called like one of the two.
#[test]
fn an_override_can_have_the_name_of_the_project_or_of_a_folder() {
    let of = |root: &str, more: &[&str], text: &str| {
        let mut packages = vec![
            format!(r#""":{{{root}}}"#),
            r#""node_modules/a":{"version":"1.0.0","dependencies":{"x":"^1.0.0"}}"#.into(),
            r#""node_modules/x":{"version":"1.2.0"}"#.into(),
        ];
        packages.extend(more.iter().map(|m| m.to_string()));
        let packages: Vec<&str> = packages.iter().map(String::as_str).collect();
        let now = format!(r#"{{{root},"overrides":{{"x":"{text}"}}}}"#);
        join(&[
            ("package.json", &now),
            ("package-lock.json", &v3(&packages)),
            ("lib/package.json", r#"{"name":"x","version":"1.0.0"}"#),
        ])
        .state("package.json")
    };
    let project = r#""name":"x","dependencies":{"a":"1"}"#;
    assert_eq!(of(project, &[], "^1.0.0"), "read");
    assert_eq!(of(project, &[], "1.0.0"), NOT_COMPARED);
    let folder = r#""name":"r","dependencies":{"a":"1","y":"file:lib"}"#;
    let lib = [
        r#""lib":{"name":"x","version":"1.0.0"}"#,
        r#""node_modules/y":{"resolved":"lib","link":true}"#,
    ];
    assert_eq!(of(folder, &lib, "^1.0.0"), "read");
    assert_eq!(of(folder, &lib, "1.0.0"), NOT_COMPARED);
}

/// Too few steps to compare an override with what the project declares are said
/// also if nothing that is installed is asked for by that name.
#[test]
fn an_override_that_is_not_compared_for_want_of_steps_is_said() {
    let long = vec!["^1.0.0"; 40].join(" || ");
    let own = format!(
        r#"{{"peerDependencies":{{"a":"{long}"}},"peerDependenciesMeta":{{"a":{{"optional":true}}}}}}"#
    );
    let file = SourceFile {
        path: "package-lock.json".into(),
        blob_oid: "b1".into(),
        kind: crate::parser::FileKind::Lockfile,
        bytes: v3(&[&format!(r#""":{own}"#)]).into_bytes(),
    };
    let rule = Override {
        name: "a".into(),
        gives: Gives::Text(Rc::from(&long[..])),
        for_all: true,
        below: None,
    };
    let of = |steps: usize| {
        let declared = Declared {
            kind: EdgeKind::Peer,
            name: "a",
            spec: &long,
            optional_peer: true,
        };
        let work = RefCell::new(Work::new(steps));
        let npm = Npm::of(Engines::default(), Npmrc::Text(FROM_EVERYWHERE));
        let rest = Rest {
            only_older: false,
            npm: &npm,
            overrides: std::slice::from_ref(&rule),
            members_known: true,
            is_changed: false,
            work: &work,
        };
        let project = [project(vec![declared])];
        let caps = &LockCaps::DEFAULT;
        occurrence(&file, &project, rest, |_| None, &Limits::DEFAULT, caps).modules[0].state
    };
    assert_eq!(of(100), StartsState::Read);
    assert_eq!(of(1), super::NOT_COMPARED);
}

/// An optional dependency decides for a peer of the same name. So what is not
/// there is that one, also if no other package lacks a peer.
#[test]
fn an_optional_dependency_decides_for_an_optional_peer_that_is_not_there() {
    let own = r#"{"dependencies":{"a":"1"}}"#;
    let a = r#""version":"1.0.0","optionalDependencies":{"b":"^9"},"peerDependencies":{"b":"^1"},"peerDependenciesMeta":{"b":{"optional":true}}"#;
    let lock = v3(&[
        &format!(r#""":{own}"#),
        &format!(r#""node_modules/a":{{{a}}}"#),
    ]);
    assert_eq!(pair(own, &lock).state("package.json"), NO_OPTIONAL);
}

/// npm keeps a lockfile without an optional dependency of which no version
/// fits.
#[test]
fn an_optional_dependency_without_an_entry_is_not_out_of_date() {
    let own = r#"{"optionalDependencies":{"f":"^3"}}"#;
    assert_eq!(state_v3(own, own), NOT_COMPARED);
    assert_eq!(state_v1(own, ""), NOT_COMPARED);
    let old = r#""f":{"version":"1.0.0","optional":true}"#;
    assert_eq!(state_v1(own, old), NOT_COMPARED);
    // The entry of the project does not list it.
    assert_eq!(state_v3(own, "{}"), STALE);
    let needed = own.replace("optionalD", "d");
    assert_eq!(state_v3(&needed, &needed), STALE);
    assert_eq!(state_v1(&needed, old), STALE);
}

/// npm does not look at every dependency when it reads a lockfile. An override
/// that is gone, or one beside a folder, leaves versions that nobody asks for,
/// and npm keeps them.
#[test]
fn a_version_that_another_package_does_not_ask_for_is_not_out_of_date() {
    let of = |own: &str, overrides: &str| {
        let x = format!(r#""name":"x",{own}"#);
        let root = r#"{"workspaces":["p/*"]}"#;
        let lock = v3(&[
            &format!(r#""":{root}"#),
            r#""node_modules/x":{"resolved":"p/x","link":true}"#,
            &format!(r#""p/x":{{{x}}}"#),
            r#""node_modules/a":{"version":"2.0.0"}"#,
            r#""node_modules/b":{"version":"1.0.0","dependencies":{"a":"^1"}}"#,
        ]);
        let now = root.replace("]}", &format!(r#"]{overrides}}}"#));
        join(&[
            ("package.json", &now),
            ("package-lock.json", &lock),
            ("p/x/package.json", &format!("{{{x}}}")),
        ])
        .state("p/x/package.json")
    };
    let b = r#""dependencies":{"b":"1"}"#;
    assert_eq!(of(b, ""), NOT_COMPARED);
    assert_eq!(of(b, r#","overrides":{"a":"2.0.0"}"#), "read");
    assert_eq!(of(b, r#","overrides":{"a":"3.0.0"}"#), NOT_COMPARED);
    // The member itself asks for another version.
    let both = r#""dependencies":{"a":"^1","b":"1"}"#;
    assert_eq!(of(both, ""), STALE);
    let optional = r#""dependencies":{"b":"1"},"optionalDependencies":{"a":"^1"}"#;
    assert_eq!(of(optional, ""), NOT_COMPARED);
}

/// A member had a copy of its own and asks for a lower version now. npm writes
/// the new text, puts one that fits further up and keeps the copy, however often
/// it locks again. One further up that nothing finds it takes away again.
#[test]
fn a_copy_that_npm_keeps_below_a_member_is_not_out_of_date() {
    let of = |locked: &str, own: &str, above: &str| {
        let (name, version) = above.split_once('@').expect("a version");
        let root = format!(r#"{{"workspaces":["p/*"],"dependencies":{{"{name}":"^1.1.0"}}}}"#);
        let m = |a: &str| format!(r#""name":"m","dependencies":{{"a":"{a}"}}"#);
        let own = format!(r#""p/m/node_modules/a":{{"version":"{own}"}}"#);
        let above = format!(r#""node_modules/{name}":{{"version":"{version}"}}"#);
        let member = ("m", &m("^1.2.0")[..], &m(locked)[..]);
        let got = members_now(&root, &[member], &[&own, &above]);
        let state = got.state("p/m/package.json");
        assert_eq!(got.state("package.json"), state);
        state
    };
    assert_eq!(of("^1.2.0", "3.0.0", "a@1.2.0"), NOT_COMPARED);
    assert_eq!(of("^1.2.0", "3.0.0", "b@1.2.0"), NOT_COMPARED);
    assert_eq!(of("^1.2.0", "1.2.0", "a@1.3.0"), "read");
    // npm changes these.
    assert_eq!(of("^3", "3.0.0", "a@1.2.0"), STALE);
    assert_eq!(of("^1.2.0", "3.0.0", "a@1.1.0"), STALE);
    // It is not known whether the one further up fits.
    let root = r#"{"workspaces":["p/*"]}"#;
    let m = r#""name":"m","dependencies":{"a":"^1.2.0"}"#;
    let own = r#""p/m/node_modules/a":{"version":"3.0.0"}"#;
    let git = r#""node_modules/a":{"resolved":"git+ssh://git@host.example/o/a.git#0123"}"#;
    let got = members_now(root, &[("m", m, m)], &[own, git]);
    assert_eq!(got.state("p/m/package.json"), NOT_COMPARED);
}

/// What lies further up can be an entry that was skipped, a link to nothing, or
/// more levels away than a walk goes. Then it is not known whether that fits,
/// and the copy below the member can be one that npm keeps.
#[test]
fn a_copy_below_a_member_with_an_unknown_one_further_up_is_not_out_of_date() {
    let of = |above: &str| {
        let root = r#"{"workspaces":["p/*"]}"#;
        let m = r#""name":"m","dependencies":{"a":"^1.2.0"}"#;
        let own = r#""p/m/node_modules/a":{"version":"3.0.0"}"#;
        members_now(root, &[("m", m, m)], &[own, above]).state("p/m/package.json")
    };
    let above = |fields: &str| of(&format!(r#""node_modules/a":{{{fields}}}"#));
    assert_eq!(above(r#""version":"1.1.0""#), STALE);
    assert_eq!(above(r#""version":7"#), NOT_COMPARED);
    assert_eq!(above(r#""resolved":"gone","link":true"#), NOT_COMPARED);

    // The member lies in the folder of another one, which has a package too.
    let deep = |walk_levels: usize| {
        let declared = r#""dependencies":{"a":"^1.2.0"}"#;
        let lock = v3(&[
            r#""":{"workspaces":["p","p/m"]}"#,
            r#""node_modules/m":{"resolved":"p/m","link":true}"#,
            r#""p":{"name":"p"}"#,
            &format!(r#""p/m":{{"name":"m",{declared}}}"#),
            r#""p/m/node_modules/a":{"version":"3.0.0"}"#,
            r#""p/node_modules/b":{"version":"1.0.0"}"#,
            r#""node_modules/a":{"version":"1.1.0"}"#,
        ]);
        let file = SourceFile {
            path: "package-lock.json".into(),
            blob_oid: "b1".into(),
            kind: crate::parser::FileKind::Lockfile,
            bytes: lock.into_bytes(),
        };
        let mut m = project(vec![Declared {
            kind: EdgeKind::Normal,
            name: "a",
            spec: "^1.2.0",
            optional_peer: false,
        }]);
        m.package.dir = "p/m".into();
        m.package.name = Some("m");
        let caps = LockCaps {
            walk_levels,
            ..LockCaps::DEFAULT
        };
        alone(&file, m, &caps).modules[0].state
    };
    assert_eq!(deep(2), super::STALE);
    assert_eq!(deep(1), super::NOT_COMPARED);
}

/// Only what the project or a member needs itself, and what does not come with
/// a package, is out of date in a version that is not asked for.
#[test]
fn what_makes_a_version_out_of_date() {
    let of = |section: &str, more: &str, mark: &str| {
        let own = format!(r#""{section}":{{"a":"^1"}}"#);
        let a = format!(r#""node_modules/a":{{"version":"2.0.0"{mark}}}"#);
        let lock = v3(&[&format!(r#""":{{{own}}}"#), &a]);
        pair(&format!("{{{own}{more}}}"), &lock).state("package.json")
    };
    assert_eq!(of("dependencies", "", ""), STALE);
    assert_eq!(of("devDependencies", "", ""), STALE);
    assert_eq!(of("optionalDependencies", "", ""), NOT_COMPARED);
    assert_eq!(of("peerDependencies", "", ""), NOT_COMPARED);
    let bundle = r#","bundleDependencies":["a"]"#;
    assert_eq!(of("dependencies", bundle, ""), NOT_COMPARED);
    // The project brought it along when the lockfile was written.
    let mark = r#","inBundle":true"#;
    assert_eq!(of("dependencies", "", mark), NOT_COMPARED);
    // A folder that is no member.
    let root = r#"{"dependencies":{"f":"file:f"}}"#;
    let f = r#"{"name":"f","version":"1.0.0","dependencies":{"a":"^1"}}"#;
    let lock = v3(&[
        &format!(r#""":{root}"#),
        &format!(r#""f":{f}"#),
        r#""node_modules/f":{"resolved":"f","link":true}"#,
        r#""node_modules/a":{"version":"2.0.0"}"#,
    ]);
    let got = join(&[
        ("package.json", root),
        ("package-lock.json", &lock),
        ("f/package.json", f),
    ]);
    assert_eq!(got.state("package.json"), NOT_COMPARED);
}

/// A folder that is asked for by its path is not a member: whether npm goes by
/// what its `package.json` says now depends on more than the lockfile.
#[test]
fn a_folder_that_changed_is_not_compared() {
    assert_eq!(through(r#"{"dependencies":{"a":"2"}}"#), NOT_COMPARED);
}

// --------------------------------------------- one test per rule in the code

/// A rule for all and one for some are two, also with one text and whichever
/// comes first.
#[test]
fn a_rule_for_some_counts_beside_the_same_one_for_all() {
    let of = |p: &str, overrides: &str| {
        let own = format!(r#""dependencies":{{"{p}":"1"}}"#);
        let lock = v3(&[
            &format!(r#""":{{{own}}}"#),
            &format!(r#""node_modules/{p}":{{"version":"1.0.0","dependencies":{{"x":"^1"}}}}"#),
            r#""node_modules/x":{"version":"2.0.0"}"#,
        ]);
        let manifest = format!(r#"{{{own},"overrides":{{{overrides}}}}}"#);
        pair(&manifest, &lock).state("package.json")
    };
    for p in ["a", "y"] {
        assert_eq!(of(p, r#""x":"2.0.0""#), "read", "{p}");
        let some = format!(r#""{p}":{{"x":"2.0.0"}}"#);
        assert_eq!(of(p, &some), NOT_COMPARED, "{p}");
        let both = of(p, &format!(r#""x":"2.0.0",{some}"#));
        assert_eq!(both, NOT_COMPARED, "{p}");
    }
}

/// The range in the address of a repository has to be met.
#[test]
fn a_range_of_a_repository_is_compared() {
    let of = |range: &str| {
        let own = format!(r#"{{"dependencies":{{"x":"o/x#semver:{range}"}}}}"#);
        let lock = v3(&[
            &format!(r#""":{own}"#),
            r#""node_modules/x":{"version":"1.2.0",
                "resolved":"git+ssh://git@github.com/o/x.git#0123"}"#,
        ]);
        pair(&own, &lock).state("package.json")
    };
    assert_eq!(of("^1"), "read");
    assert_eq!(of("^2"), NOT_COMPARED);
}

/// A rule gives a version from a registry, and a package from elsewhere can
/// have the same one.
#[test]
fn an_override_is_not_held_to_a_package_from_an_address() {
    let of = |resolved: &str| {
        let own = r#"{"dependencies":{"a":"1"},"overrides":{"b":"1.0.0"}}"#;
        let lock = v3(&[
            r#""":{"dependencies":{"a":"1"}}"#,
            r#""node_modules/a":{"version":"1.0.0","dependencies":{"b":"^1"}}"#,
            &format!(r#""node_modules/b":{{"version":"1.0.0","resolved":"{resolved}"}}"#),
        ]);
        pair(own, &lock).state("package.json")
    };
    let registry = "https://registry.npmjs.org/b/-/b-1.0.0.tgz";
    assert_eq!(of(registry), "read");
    assert_eq!(of("git+ssh://git@github.com/o/b.git#0123"), NOT_COMPARED);
}

/// The lockfile's own entry can have a name in two sections, and the last one
/// that npm reads decides.
#[test]
fn the_last_section_of_an_entry_decides() {
    let of = |first: &str, second: &str| {
        let a = format!(
            r#""node_modules/a":{{"version":"1.0.0","{first}":{{"b":"^9"}},"{second}":{{"b":"^1"}}}}"#
        );
        let own = r#"{"dependencies":{"a":"1"}}"#;
        let b = r#""node_modules/b":{"version":"1.0.0"}"#;
        pair(own, &v3(&[&format!(r#""":{own}"#), &a, b])).state("package.json")
    };
    assert_eq!(of("peerDependencies", "optionalDependencies"), "read");
    assert_eq!(of("peerDependencies", "dependencies"), "read");
    let last = of("optionalDependencies", "peerDependencies");
    assert_eq!(last, NOT_COMPARED);
}

/// In a version 1 file a tag is met by a package of a registry that has an
/// address, and by nothing from elsewhere.
#[test]
fn a_tag_in_a_version_1_file_is_held_to_where_a_package_is_from() {
    let of = |b: &str| {
        let own = r#"{"dependencies":{"a":"1"}}"#;
        let a = r#""a":{"version":"1.0.0","requires":{"b":"latest"}}"#;
        pair(own, &v1(&[a, &format!(r#""b":{{{b}}}"#)])).state("package.json")
    };
    let address = r#""resolved":"https://registry.npmjs.org/b/-/b-1.0.0.tgz""#;
    assert_eq!(of(&format!(r#""version":"1.0.0",{address}"#)), V1_AGREES);
    assert_eq!(of(r#""version":"1.0.0""#), NOT_COMPARED);
    let archive = r#""version":"https://host.example/b.tgz""#;
    assert_eq!(of(archive), V1_AGREES);
}

// ------------------------------------------ what `npm ci` accepts a file for

/// A project with the members `m` and `n`, each of which needs `a`, where the
/// lockfile has these entries for their links.
fn linked(m: &str, links: &[&str]) -> Joined {
    let needs = r#""dependencies":{"a":"1"}"#;
    let root = format!(r#"{{"workspaces":["m","n"],{needs}}}"#);
    let n = format!(r#"{{"name":"n","version":"1.0.0",{needs}}}"#);
    let m = format!(r#"{{{m}"version":"1.0.0",{needs}}}"#);
    let mut all = vec![
        format!(r#""":{root}"#),
        format!(r#""m":{{"version":"1.0.0",{needs}}}"#),
        format!(r#""n":{{"version":"1.0.0",{needs}}}"#),
        r#""node_modules/a":{"version":"1.2.0"}"#.to_string(),
    ];
    all.extend(links.iter().map(|l| l.to_string()));
    let all: Vec<&str> = all.iter().map(String::as_str).collect();
    join(&[
        ("package.json", &root),
        ("package-lock.json", &v3(&all)),
        ("m/package.json", &m),
        ("n/package.json", &n),
    ])
}

/// The project asks for each member by its folder. `npm ci` refuses a lockfile
/// in which the member's name is not linked to it.
#[test]
fn a_member_without_its_link_is_out_of_date() {
    let of = |name: &str, link: &[&str]| {
        let n = r#""node_modules/n":{"resolved":"n","link":true}"#;
        let links: Vec<&str> = [n].iter().chain(link).copied().collect();
        let got = linked(name, &links);
        ["package.json", "m/package.json", "n/package.json"].map(|p| got.state(p))
    };
    let m = r#""name":"m","#;
    let right = r#""node_modules/m":{"resolved":"m","link":true}"#;
    assert_eq!(of(m, &[right]), ["read"; 3]);
    assert_eq!(of("", &[right]), ["read"; 3]);
    for wrong in [
        &[][..],
        &[r#""node_modules/m":{"resolved":"n","link":true}"#],
        &[r#""node_modules/m":{"resolved":"","link":true}"#],
        &[r#""node_modules/m":{"resolved":"gone","link":true}"#],
        &[r#""node_modules/m":{"version":"1.0.0"}"#],
        &[r#""node_modules/other":{"resolved":"m","link":true}"#],
        &[r#""n/node_modules/m":{"resolved":"m","link":true}"#],
    ] {
        assert_eq!(of(m, wrong), [STALE; 3], "{wrong:?}");
    }
    // It has another name now.
    assert_eq!(of(r#""name":"q","#, &[right]), [STALE; 3]);
}

/// One without a name has that of its folder, and of the scope above it.
#[test]
fn a_member_in_the_folder_of_a_scope_is_linked_with_it() {
    let of = |link: &str| {
        let root = r#"{"workspaces":["p/@s/m"]}"#;
        let m = r#"{"dependencies":{"a":"1"}}"#;
        let lock = v3(&[
            &format!(r#""":{root}"#),
            &format!(r#""p/@s/m":{m}"#),
            &format!(r#""node_modules/{link}":{{"resolved":"p/@s/m","link":true}}"#),
            r#""node_modules/a":{"version":"1.2.0"}"#,
        ]);
        join(&[
            ("package.json", root),
            ("package-lock.json", &lock),
            ("p/@s/m/package.json", m),
        ])
        .state("p/@s/m/package.json")
    };
    assert_eq!(of("@s/m"), "read");
    assert_eq!(of("m"), STALE);
}

/// A link that leads nowhere stops npm, also if nothing asks for its name.
#[test]
fn a_link_that_leads_nowhere_is_not_read_past() {
    let links = [
        r#""node_modules/m":{"resolved":"m","link":true}"#,
        r#""node_modules/n":{"resolved":"n","link":true}"#,
        r#""node_modules/q":{"resolved":"gone","link":true}"#,
    ];
    let of = |links| linked(r#""name":"m","#, links).state("m/package.json");
    assert_eq!(of(&links), NOT_COMPARED);
    assert_eq!(of(&links[..2]), "read");
}

/// npm 11 looks for the folder that a member asks for by its path from the
/// project, as soon as a rule has the name: also one that is only for what is
/// below it. `npm ls` calls it invalid then.
#[test]
fn a_rule_for_a_folder_that_a_member_asks_for_is_not_compared() {
    let of = |rules: &str, by_root: bool, asked: &str| {
        let of_b = format!(r#","dependencies":{{"b":"{asked}"}}"#);
        let (in_root, in_m) = match by_root {
            true => (&of_b[..], ""),
            false => ("", &of_b[..]),
        };
        let root = format!(r#"{{"workspaces":["p/*"],"overrides":{{{rules}}}{in_root}}}"#);
        let m = format!(r#""name":"m","version":"1.0.0"{in_m}"#);
        let b = r#""name":"b","version":"1.0.0","dependencies":{"a":"1"}"#;
        let a = r#""node_modules/a":{"version":"1.2.0"}"#;
        let got = members_now(&root, &[("m", &m, &m), ("b", b, b)], &[a]);
        got.state(match by_root {
            true => "package.json",
            false => "p/m/package.json",
        })
    };
    let below = r#""b":{"x":"1.0.0"}"#;
    assert_eq!(of(below, false, "file:../b"), NOT_COMPARED);
    let deeper = r#""q":{"b":{"x":"1.0.0"}}"#;
    assert_eq!(of(deeper, false, "file:../b"), NOT_COMPARED);
    // From the project it is the same folder.
    assert_eq!(of(below, true, "file:p/b"), "read");
    assert_eq!(of(below, false, "^1.0.0"), "read");
    assert_eq!(of(r#""x":"1.0.0""#, false, "file:../b"), "read");
}

/// npm passes over some members, and there is nothing to bring up to date.
#[test]
fn a_member_that_npm_leaves_out_is_not_out_of_date() {
    let of = |globs: &str, dir: &str, optional: &str, more: &[&str]| {
        let needs = r#""dependencies":{"a":"1"}"#;
        let root = format!(r#"{{"workspaces":[{globs}],{needs}{optional}}}"#);
        let own = format!(r#""":{root}"#);
        let mut all = vec![
            &own[..],
            r#""node_modules/a":{"version":"1.2.0"}"#,
            r#""node_modules/m":{"resolved":"p/m","link":true}"#,
            r#""p/m":{"version":"1.0.0"}"#,
        ];
        all.extend(more);
        let n = format!(r#"{{"name":"n",{needs}}}"#);
        let n_path = format!("p/{dir}/package.json");
        let got = join(&[
            ("package.json", &root),
            ("package-lock.json", &v3(&all)),
            ("p/m/package.json", r#"{"name":"m","version":"1.0.0"}"#),
            (&n_path, &n),
        ]);
        [got.state("package.json"), got.state(&n_path)]
    };
    // A new one.
    assert_eq!(of(r#""p/*""#, "n", "", &[]), [STALE, NO_ENTRY]);
    // The glob leaves it out for npm, wherever it stands.
    let without = r#""!p/n","p/*""#;
    assert_eq!(of(without, "n", "", &[]), [NOT_COMPARED; 2]);
    // A `*` does not stand for a dot.
    assert_eq!(of(r#""p/*""#, ".n", "", &[]), [NOT_COMPARED; 2]);
    // Something names its folder, so it has an entry and still no link.
    let entry = r#""p/.n":{"name":"n","dependencies":{"a":"1"}}"#;
    assert_eq!(of(r#""p/*""#, ".n", "", &[entry]), [NOT_COMPARED; 2]);
    // The entry is there and was not read.
    let odd = r#""p/n":7"#;
    assert_eq!(of(r#""p/*""#, "n", "", &[odd]), [NOT_COMPARED; 2]);
    // The project can do without it.
    for (name, spec) in [("n", "*"), ("n", "file:p/n"), ("alias", "file:p/n")] {
        let optional = format!(r#","optionalDependencies":{{"{name}":"{spec}"}}"#);
        let [_, n] = of(r#""p/*""#, "n", &optional, &[]);
        assert_eq!(n, NOT_COMPARED, "{name} {spec}");
    }
}

/// npm takes a folder outside the project for a member if a glob names it. Here
/// it counts for none, so it is not known what it needs.
#[test]
fn a_member_outside_the_project_is_not_out_of_date() {
    let of = |glob: &str| {
        let own = format!(r#"{{"workspaces":["{glob}"],"dependencies":{{"a":"1"}}}}"#);
        let lock = v3(&[
            &format!(r#""":{own}"#),
            r#""../l":{"version":"1.0.0"}"#,
            r#""node_modules/a":{"version":"1.2.0"}"#,
            r#""node_modules/l":{"resolved":"../l","link":true}"#,
        ]);
        join(&[
            ("app/package.json", &own),
            ("app/package-lock.json", &lock),
            ("l/package.json", r#"{"name":"l","version":"1.0.0"}"#),
        ])
        .state("app/package.json")
    };
    assert_eq!(of("../l"), NOT_COMPARED);
    assert_eq!(of("p/*"), STALE);
}

/// A version that was changed by hand: npm still knows the package by its
/// address and leaves it.
#[test]
fn a_version_that_is_not_that_of_the_address_is_not_out_of_date() {
    let own = r#"{"dependencies":{"a":"^1.0.0"}}"#;
    let resolved = |v: &str| format!(r#","resolved":"https://r.example/a/-/a-{v}.tgz""#);
    let v3_of = |from: &str| {
        let a = format!(r#""node_modules/a":{{"version":"2.0.0"{from}}}"#);
        pair(own, &v3(&[&format!(r#""":{own}"#), &a])).state("package.json")
    };
    let v1_of = |from: &str| state_v1(own, &format!(r#""a":{{"version":"2.0.0"{from}}}"#));
    for of in [&v3_of as &dyn Fn(&str) -> String, &v1_of] {
        assert_eq!(of(&resolved("2.0.0")), STALE);
        assert_eq!(of(&resolved("1.0.0")), NOT_COMPARED);
        assert_eq!(of(""), STALE);
    }
}

/// An entry that is there and was not read is not a missing one.
#[test]
fn a_dependency_whose_entry_is_not_read_is_not_out_of_date() {
    let own = r#"{"dependencies":{"a":"1"}}"#;
    let a = r#""node_modules/a":{"resolved":"https://r.example/a/-/a-1.0.0.tgz"}"#;
    let got = pair(own, &v3(&[&format!(r#""":{own}"#), a]));
    assert_eq!(got.state("package.json"), MISSING);
    assert_eq!(state_v1(own, r#""a":{}"#), MISSING);
}

/// The folder of a member can be linked under the name of another package.
#[test]
fn a_member_under_another_name_is_not_out_of_date() {
    let root = r#"{"workspaces":["p/*"],"dependencies":{"q":"1"}}"#;
    let q = r#""node_modules/q":{"resolved":"p/m","link":true}"#;
    // Also one that goes by the name of its folder.
    for m in [r#""name":"m","version":"1.0.0""#, r#""version":"1.0.0""#] {
        let got = members_now(root, &[("m", m, m)], &[q]);
        assert_eq!(got.state("package.json"), NOT_COMPARED, "{m}");
    }
}

/// What a package does not name in its `bundleDependencies` it takes from
/// wherever it is.
#[test]
fn a_list_of_what_comes_along_is_for_the_names_in_it() {
    let needs = r#""dependencies":{"k":"1","l":"2"},"bundleDependencies":["k"]"#;
    let k = r#""node_modules/a/node_modules/k":{"version":"1.0.0","inBundle":true}"#;
    assert_eq!(bundling(needs, &[k]), "read");
    let both = needs.replace(r#"["k"]"#, r#"["k","l"]"#);
    assert_eq!(bundling(&both, &[k]), MISSING);
}

/// The lockfile that a package of the repository has in its own folder decides
/// on nothing in the one of the project.
#[test]
fn a_mark_at_a_package_of_the_repository_is_passed_over() {
    let mark = r#","hasShrinkwrap":true"#;
    // An override reaches what is below the project.
    let own = r#""dependencies":{"q":"1"},"overrides":{"x":"2.0.0"}"#;
    let of = |mark: &str| {
        let lock = v3(&[
            &format!(r#""":{{{own}{mark}}}"#),
            r#""node_modules/q":{"version":"1.0.0","dependencies":{"x":"1"}}"#,
            r#""node_modules/x":{"version":"2.0.0"}"#,
        ]);
        pair(&format!("{{{own}}}"), &lock).state("package.json")
    };
    assert_eq!(of(""), "read");
    assert_eq!(of(mark), "read");
    // A peer in the folder of who asks for it is moved below a member too.
    let of = |mark: &str| {
        let m = r#""name":"m","dependencies":{"q":"1"}"#;
        let more = [
            r#""p/m/node_modules/q":{"version":"1.0.0","peerDependencies":{"c":"1"}}"#,
            r#""p/m/node_modules/q/node_modules/c":{"version":"1.0.0"}"#,
        ];
        let locked = format!("{m}{mark}");
        let root = r#"{"workspaces":["p/*"]}"#;
        members_now(root, &[("m", m, &locked)], &more).state("p/m/package.json")
    };
    assert_eq!(of(""), NOT_COMPARED);
    assert_eq!(of(mark), NOT_COMPARED);
}

// ------------------------------- what the rows and the join both decide

/// What the parser gives for these files, with these links in the tree.
fn parsed(files: &[(&str, &str)], links: &[&str]) -> crate::parser::ParseOutput {
    let id = crate::SnapshotId {
        repo_id: "acme/app".into(),
        ref_name: "refs/heads/main".into(),
        commit: "c1".into(),
    };
    let files: Vec<SourceFile> = files
        .iter()
        .map(|(path, text)| SourceFile {
            path: (*path).into(),
            blob_oid: format!("b-{path}"),
            kind: crate::parser::FileKind::Manifest,
            bytes: text.as_bytes().to_vec(),
        })
        .collect();
    let links: Vec<String> = links.iter().map(|l| (*l).to_string()).collect();
    crate::EcosystemParser::parse(
        &crate::js::JsParser,
        &crate::ParseInput {
            snapshot: &id,
            files: &files,
            unread: &[],
            gitlinks: &[],
            symlinks: &links,
            superproject_url: "https://example.test/x.git",
            limits: &Limits::DEFAULT,
        },
    )
}

/// npm 6 installs a package that only `bundleDependencies` names, and later
/// versions, which write version 2 and 3, do not. It has a row either way.
#[test]
fn a_package_that_is_only_bundled_counts_for_version_1() {
    let both = r#"{"dependencies":{"b":"1"},"bundleDependencies":["a"]}"#;
    let alone = r#"{"bundleDependencies":["a"]}"#;
    let (a, b) = (r#""a":{"version":"1.2.0"}"#, r#""b":{"version":"1.0.0"}"#);
    let in_v3 = |own: &str| {
        let own = format!(r#""":{own}"#);
        v3(&[&own, r#""node_modules/b":{"version":"1.0.0"}"#])
    };
    assert_eq!(pair(both, &in_v3(both)).state("package.json"), "read");
    let none = v3(&[&format!(r#""":{alone}"#)]);
    assert_eq!(pair(alone, &none).state("package.json"), "read");
    let overridden =
        r#"{"dependencies":{"b":"1"},"bundleDependencies":["a"],"overrides":{"a":"1.1.0"}}"#;
    assert_eq!(pair(overridden, &in_v3(both)).state("package.json"), "read");
    assert_eq!(pair(both, &v1(&[a, b])).state("package.json"), V1_AGREES);
    assert_eq!(pair(both, &v1(&[b])).state("package.json"), STALE);
    assert_eq!(pair(alone, &v1(&[])).state("package.json"), STALE);
    let rows = parsed(&[("package.json", both)], &[]).dependencies;
    assert!(rows.iter().any(|d| d.coordinate.name == "a"));
}

/// The package that a specifier gives is the one of the row, and the one
/// that the lockfile has to have.
#[test]
fn an_alias_is_the_same_package_in_the_row_and_in_the_lockfile() {
    for (spec, name, state) in [
        ("npm:real@^1.0.0", "real", "read"),
        ("npm:real", "real", "read"),
        ("npm:real@", "real", "read"),
        ("npm:real@1.x ", "real", "read"),
        // npm takes blanks before the `npm:` for a part of a tag.
        (" npm:real@1.x ", "real", STALE),
        ("npm:@s/other@1", "@s/other", STALE),
        ("npm:other", "other", STALE),
        // What npm refuses.
        ("npm:^1.0.0", "x", STALE),
        ("npm:real@npm:other@1", "x", STALE),
        ("npm:real@github:o/r", "x", STALE),
    ] {
        let manifest = format!(r#"{{"dependencies":{{"x":"{spec}"}}}}"#);
        for (lock, state) in [
            (
                v3(&[
                    r#""":{"dependencies":{"x":"npm:real@1.2.0"}}"#,
                    r#""node_modules/x":{"name":"real","version":"1.2.0"}"#,
                ]),
                state,
            ),
            (
                v1(&[r#""x":{"version":"npm:real@1.2.0"}"#]),
                match (state, name) {
                    ("read", _) => V1_AGREES,
                    (_, "x") => NOT_COMPARED,
                    _ => STALE,
                },
            ),
        ] {
            let files = [
                ("package.json", manifest.as_str()),
                ("package-lock.json", lock.as_str()),
            ];
            assert_eq!(join(&files).state("package.json"), state, "{spec}");
            let mut rows = parsed(&files, &[]).dependencies;
            // A locked row has the name of the entry.
            rows.retain(|d| d.locked_version.is_none());
            assert!(!rows.is_empty(), "{spec}");
            assert!(rows.iter().all(|d| d.coordinate.name == name), "{spec}");
        }
    }
}

/// `npm:2` is the package `2` in the row, in the locked row and in the join,
/// and any version of it is what the manifest asks for.
#[test]
fn a_number_after_npm_is_the_same_package_in_the_row_and_in_the_lockfile() {
    // The lockfile alone says too that the tool is npm.
    let tool = r#""packageManager":"npm@10.9.9","#;
    for (name, tool) in [("2", tool), ("1.1.1", tool), ("2", ""), ("1.1.1", "")] {
        let manifest = format!(r#"{{{tool}"dependencies":{{"x":"npm:{name}"}}}}"#);
        let asks = format!(r#""":{{"dependencies":{{"x":"npm:{name}"}}}}"#);
        let is =
            |package: &str| format!(r#""node_modules/x":{{"name":"{package}","version":"1.0.0"}}"#);
        let own = r#""node_modules/x":{"version":"2.0.0"}"#;
        let old = |version: &str| v1(&[&format!(r#""x":{{"version":"{version}"}}"#)]);
        for (lock, package, state) in [
            (v3(&[&asks, &is(name)]), name, "read"),
            // Another package, and the version 2.0.0 of the package `x`: the
            // lockfile asks for the same and has something else.
            (v3(&[&asks, &is("other")]), "other", NOT_COMPARED),
            (v3(&[&asks, own]), "x", NOT_COMPARED),
            (old(&format!("npm:{name}@1.0.0")), name, V1_AGREES),
            (old("2.0.0"), "x", STALE),
        ] {
            let files = [
                ("package.json", manifest.as_str()),
                ("package-lock.json", lock.as_str()),
            ];
            assert_eq!(join(&files).state("package.json"), state, "{lock}");
            for row in parsed(&files, &[]).dependencies {
                let want = if row.locked_version.is_some() {
                    package
                } else {
                    name
                };
                assert_eq!(row.coordinate.name, want, "{lock}");
            }
        }
    }
}

/// A package below more workspaces than it is compared with, or for which the
/// steps are used up, says so, and its lockfile is not taken for read.
#[test]
fn a_package_that_is_not_compared_with_all_workspaces_is_not_read() {
    let of = |depth: usize, max_steps: usize| {
        let root = r#"{"workspaces":["**"]}"#;
        let mut files: Vec<(String, String)> = (0..depth)
            .map(|i| (format!("{}package.json", "n/".repeat(i)), root.to_string()))
            .collect();
        let dir = "n/".repeat(depth);
        let own = format!("{dir}package.json");
        files.push((own.clone(), r#"{"dependencies":{"a":"1"}}"#.to_string()));
        let near = format!("{}package-lock.json", "n/".repeat(depth - 1));
        let lock = v3(&[
            r#""":{"workspaces":["**"]}"#,
            r#""n":{"dependencies":{"a":"1"}}"#,
            r#""node_modules/n":{"resolved":"n","link":true}"#,
            r#""node_modules/a":{"version":"1.2.0"}"#,
        ]);
        files.push((near, lock));
        let files: Vec<SourceFile> = files
            .into_iter()
            .map(|(path, text)| SourceFile {
                kind: match path.ends_with("lock.json") {
                    true => crate::parser::FileKind::Lockfile,
                    false => crate::parser::FileKind::Manifest,
                },
                blob_oid: "b".into(),
                bytes: text.into_bytes(),
                path,
            })
            .collect();
        let snapshot = crate::model::SnapshotId {
            repo_id: "h/a".into(),
            ref_name: "refs/heads/main".into(),
            commit: "c".into(),
        };
        let limits = Limits {
            max_steps,
            ..Limits::DEFAULT
        };
        let input = crate::parser::ParseInput {
            snapshot: &snapshot,
            files: &files,
            unread: &[],
            gitlinks: &[],
            symlinks: &[],
            superproject_url: "",
            limits: &limits,
        };
        let out = crate::parser::EcosystemParser::parse(&crate::js::JsParser, &input);
        let work = crate::model::not_in_full::WORK;
        let mut notes = out.diagnostics.iter();
        let noted = notes.any(|d| d.message == work && d.provenance.path == own);
        let module = out.modules.iter().position(|m| m.manifest_path == own);
        let module = ModuleIdx(module.unwrap() as u32);
        let states = out.locks.iter().flat_map(|l| &l.modules);
        let state = states.filter(|m| m.module == module).map(|m| m.state);
        (noted, state.collect::<Vec<_>>())
    };
    let read = crate::facts::locks::StartsState::Read;
    let most = Limits::DEFAULT.max_steps;
    assert_eq!(of(1, most), (false, vec![read]));
    for (depth, steps) in [(20, most), (1, 1)] {
        let (noted, states) = of(depth, steps);
        assert!(noted, "{depth} {steps}");
        assert_eq!(states.len(), 1, "{depth} {steps}");
        assert!(states[0] != read, "{depth} {steps}");
    }
}

/// An override that puts another package in the place of one is noted, and
/// the join does not take the lockfile for read. One of a version does
/// neither. Both sides read the key and `$name` alike.
#[test]
fn an_override_means_the_same_for_the_note_and_for_the_lockfile() {
    let run = |rules: &str, name: &str| {
        let root = format!(
            r#"{{"dependencies":{{"b":"1","w":"^1.0.0","y":"npm:real@1"}},"overrides":{{{rules}}}}}"#
        );
        let lock = v3(&[
            r#""":{"dependencies":{"b":"1","w":"^1.0.0","y":"npm:real@1"}}"#,
            &format!(r#""node_modules/a":{{"name":"{name}","version":"1.2.0"}}"#),
            r#""node_modules/b":{"version":"1.0.0","dependencies":{"a":"^1.0.0"}}"#,
            r#""node_modules/w":{"version":"1.0.0"}"#,
            r#""node_modules/y":{"name":"real","version":"1.2.0"}"#,
        ]);
        let files = [
            ("package.json", root.as_str()),
            ("package-lock.json", lock.as_str()),
        ];
        let notes = parsed(&files, &[]).diagnostics;
        let elsewhere = crate::model::not_in_full::ELSEWHERE;
        let noted = notes.iter().any(|d| d.message == elsewhere);
        (noted, join(&files).state("package.json"))
    };
    let same = (false, "read".to_string());
    let other = (true, NOT_COMPARED.to_string());
    for rules in [
        r#""a":"1.2.0""#,
        r#""a":"^1.0.0""#,
        r#""a":"$w""#,
        r#""b":{"a":"1.2.0"}"#,
        r#""a":{".":"1.2.0"}"#,
        r#""a@1":"1.2.0""#,
        r#""a@>=1":"1.2.0""#,
        r#""a":"""#,
    ] {
        assert_eq!(run(rules, "a"), same, "{rules}");
    }
    for rules in [
        r#""a":"npm:real@1.2.0""#,
        r#""a":"npm:real""#,
        r#""a":"$y""#,
        r#""a":"$none""#,
        r#""b":{"a":"npm:real@1"}"#,
        r#""a":{".":"npm:real@1"}"#,
        r#""a@>=1":"npm:real@1""#,
        r#""a":"github:o/r""#,
        r#""a":1"#,
    ] {
        assert_eq!(run(rules, "real"), other, "{rules}");
    }
}

/// npm follows a link to a member. The package it leads to is not read as
/// one, so what the lockfile should have of it is not known.
#[test]
fn a_member_that_is_a_link_leaves_the_lockfile_in_doubt() {
    let run = |globs: &str, links: &[&str]| {
        let root = format!(r#"{{"workspaces":[{globs}],"dependencies":{{"a":"1"}}}}"#);
        let lock = v3(&[
            r#""":{"dependencies":{"a":"1"}}"#,
            r#""node_modules/a":{"version":"1.2.0"}"#,
        ]);
        let out = parsed(
            &[("package.json", &root), ("package-lock.json", &lock)],
            links,
        );
        assert_eq!(out.locks.len(), 1);
        out.locks[0].modules[0].state
    };
    let read = StartsState::Read;
    assert_eq!(run(r#""p/*""#, &[]), read);
    assert_eq!(run(r#""p/*""#, &["docs/latest", "node_modules/x"]), read);
    assert_eq!(run(r#""p/*""#, &["p/x"]), NOT_COMPARED_STATE);
    assert_eq!(run(r#""p/x""#, &["p/x"]), NOT_COMPARED_STATE);
    // Below a folder that is a link.
    assert_eq!(run(r#""p/*""#, &["p"]), NOT_COMPARED_STATE);
    assert_eq!(run(r#""p/x""#, &["p"]), NOT_COMPARED_STATE);
    // Globs that are not compared with the link.
    let many: Vec<String> = (0..70).map(|i| format!("\"q{i}/*\"")).collect();
    assert_eq!(run(&many.join(","), &["p"]), NOT_COMPARED_STATE);
    assert_eq!(run(&many.join(","), &[]), read);
    // One that is not there at all is no member for npm.
    assert_eq!(run(r#""p/x""#, &[]), read);
}

/// A name with `..` is the folder that it leads to, as for the note on a
/// member that is missing.
#[test]
fn a_member_can_be_named_by_a_way_back() {
    for globs in [r#""p/../x""#, r#""p/../x*""#, r#""./q/.././x/""#] {
        let root = format!(r#"{{"workspaces":[{globs}]}}"#);
        let x = r#"{"name":"x","dependencies":{"a":"1"}}"#;
        let files = [("package.json", root.as_str()), ("x/package.json", x)];
        let lock = v3(&[
            &format!(r#""":{root}"#),
            r#""x":{"dependencies":{"a":"1"}}"#,
            r#""node_modules/x":{"resolved":"x","link":true}"#,
            r#""node_modules/a":{"version":"1.2.0"}"#,
        ]);
        let all = [files[0], files[1], ("package-lock.json", &lock)];
        assert_eq!(join(&all).state("x/package.json"), "read", "{globs}");
        // A new member, which the lockfile does not have.
        let old = v3(&[&format!(r#""":{root}"#)]);
        let all = [files[0], files[1], ("package-lock.json", &old)];
        assert_eq!(join(&all).state("x/package.json"), NO_ENTRY, "{globs}");
        let notes = parsed(&all, &[]).diagnostics;
        assert!(notes.is_empty(), "{globs}: {notes:?}");
    }
}

/// `devEngines` can name another tool than the one of the lockfile. That
/// lockfile is not in force then, and `npm:word`, which is a package for npm
/// and can be a tag for yarn, is not certain.
#[test]
fn dev_engines_count_for_the_lockfile_and_for_an_alias() {
    let of = |manager: &str, tools: &str| {
        let root = format!(
            r#"{{{manager}"devEngines":{{"packageManager":{tools}}},"dependencies":{{"x":"npm:real"}}}}"#
        );
        let lock = v3(&[
            r#""":{"dependencies":{"x":"npm:real"}}"#,
            r#""node_modules/x":{"name":"real","version":"1.2.0"}"#,
        ]);
        let files = [
            ("package.json", root.as_str()),
            ("package-lock.json", lock.as_str()),
        ];
        let notes = parsed(&files, &[]).diagnostics;
        let entry = crate::model::not_in_full::ENTRY;
        let noted = notes.iter().any(|d| d.message == entry);
        (noted, join(&files).0.locks[0].modules.len())
    };
    let run = |tools: &str| of("", tools);
    assert_eq!(run(r#"{"name":"npm"}"#), (false, 1));
    assert_eq!(run("[]"), (false, 1));
    assert_eq!(run(r#"{"name":"yarn"}"#), (true, 0));
    // No tool has such a name: the version stands in a field of its own.
    assert_eq!(run(r#"{"name":"npm@10"}"#), (true, 0));
    // `packageManager` goes first.
    let named = r#""packageManager":"npm@10.9.0","#;
    assert_eq!(of(named, r#"{"name":"yarn"}"#), (false, 1));
    // It can be either.
    assert_eq!(run(r#"[{"name":"yarn"},{"name":"npm"}]"#), (true, 1));
}

/// The locked row has the name and the version of the entry. That is another
/// package than the one that is asked for if an override gave it, or if npm
/// took an alias of the root for a member's dependency of that name.
#[test]
fn a_locked_row_has_the_name_of_the_entry() {
    let run = |spec: &str, lock: &str| {
        let root = format!(r#"{{"dependencies":{{"a":"{spec}"}}}}"#);
        let files = [("package.json", root.as_str()), ("package-lock.json", lock)];
        let rows = parsed(&files, &[]).dependencies;
        let locked = rows.iter().filter(|d| d.locked_version.is_some());
        let all: Vec<String> = locked
            .map(|d| {
                format!(
                    "{} {}",
                    d.coordinate.name,
                    d.locked_version.as_ref().unwrap()
                )
            })
            .collect();
        assert_eq!(rows.len(), 1 + all.len());
        all
    };
    let v3 = |entry: &str| {
        v3(&[&format!(
            r#""node_modules/a":{{{entry},"version":"1.2.0"}}"#
        )])
    };
    let named = v3(r#""name":"real""#);
    let plain = v3(r#""dev":true"#);
    assert_eq!(run("^1.0.0", &named), ["real 1.2.0"]);
    assert_eq!(run("npm:real@1", &named), ["real 1.2.0"]);
    assert_eq!(run("npm:real@1", &plain), ["a 1.2.0"]);
    assert_eq!(run("^1.0.0", &plain), ["a 1.2.0"]);
    let old = v1(&[r#""a":{"version":"npm:@s/real@1.2.0"}"#]);
    assert_eq!(run("npm:@s/real@1", &old), ["@s/real 1.2.0"]);
    assert_eq!(run("^1.0.0", &old), ["@s/real 1.2.0"]);
    let old = v1(&[r#""a":{"version":"1.2.0"}"#]);
    assert_eq!(run("npm:real@1", &old), ["a 1.2.0"]);
}

/// An `npm:` text that npm refuses agrees with nothing, also when it leads to
/// a member, or when a package in the lockfile has it.
#[test]
fn an_alias_that_npm_refuses_agrees_with_nothing() {
    for refused in ["npm:^1.0.0", "npm:b@npm:b@1", "npm:b@github:o/r"] {
        let own = r#""version":"1.0.0""#;
        assert_eq!(on_a_member(false, "npm:b@^1.0.0", refused, own), STALE);
        let manifest = r#"{"dependencies":{"c":"1"}}"#;
        let lock = |spec: &str| {
            v3(&[
                &format!(r#""":{manifest}"#),
                &format!(
                    r#""node_modules/c":{{"version":"1.0.0","dependencies":{{"b":"{spec}"}}}}"#
                ),
                r#""node_modules/b":{"version":"1.0.0"}"#,
            ])
        };
        let state = |spec: &str| pair(manifest, &lock(spec)).state("package.json");
        assert_eq!(state("npm:b@^1.0.0"), "read");
        assert_eq!(state(refused), NOT_COMPARED, "{refused}");
    }
}

/// Of a lockfile that cannot be read the version is not known, so what is only
/// bundled can be in it.
#[test]
fn a_package_that_is_only_bundled_counts_beside_a_broken_lockfile() {
    let state = |manifest: &str| pair(manifest, "{").state("package.json");
    assert_eq!(state("{}"), "read");
    let bundled = state(r#"{"bundleDependencies":["a"]}"#);
    assert_eq!(bundled, state(r#"{"dependencies":{"a":"1"}}"#));
    assert_eq!(bundled, "not_read");
}

// ------------------------------- members that are not seen

/// What the first module of the lockfile in `at` is, with these files, links
/// and manifests that were not given.
fn first_state(files: &[(&str, &[u8])], links: &[&str], unread: &[&str], at: &str) -> StartsState {
    let id = crate::SnapshotId {
        repo_id: "acme/app".into(),
        ref_name: "refs/heads/main".into(),
        commit: "c1".into(),
    };
    let files: Vec<SourceFile> = files
        .iter()
        .map(|(path, bytes)| SourceFile {
            path: (*path).into(),
            blob_oid: format!("b-{path}"),
            kind: crate::parser::FileKind::Manifest,
            bytes: bytes.to_vec(),
        })
        .collect();
    let owned = |all: &[&str]| -> Vec<String> { all.iter().map(|l| (*l).to_string()).collect() };
    let out = crate::EcosystemParser::parse(
        &crate::js::JsParser,
        &crate::ParseInput {
            snapshot: &id,
            files: &files,
            unread: &owned(unread),
            gitlinks: &[],
            symlinks: &owned(links),
            superproject_url: "https://example.test/x.git",
            limits: &Limits::DEFAULT,
        },
    );
    let lock = out.locks.iter().find(|l| l.path == at).unwrap();
    // Whoever reads the notes is told too.
    let state = lock.modules[0].state;
    let noted = !out.diagnostics.is_empty() || !unread.is_empty();
    assert!(state == StartsState::Read || noted, "no note: {links:?}");
    state
}

/// A workspace whose lockfile has all that can be seen: the root, and `p`.
fn with_p(globs: &str) -> [(&'static str, String); 3] {
    let root = format!(r#"{{"workspaces":[{globs}],"dependencies":{{"a":"1"}}}}"#);
    let p = r#"{"name":"p","version":"1.0.0","dependencies":{"a":"1"}}"#;
    let lock = v3(&[
        r#""":{"dependencies":{"a":"1"}}"#,
        r#""node_modules/a":{"version":"1.2.0"}"#,
        r#""node_modules/p":{"resolved":"p","link":true}"#,
        r#""p":{"version":"1.0.0","dependencies":{"a":"1"}}"#,
    ]);
    [
        ("package.json", root),
        ("p/package.json", p.to_string()),
        ("package-lock.json", lock),
    ]
}

fn state_with_p(globs: &str, links: &[&str], unread: &[&str]) -> StartsState {
    let all = with_p(globs);
    let files: Vec<(&str, &[u8])> = all.iter().map(|(p, t)| (*p, t.as_bytes())).collect();
    first_state(&files, links, unread, "package-lock.json")
}

/// npm looks for members below a member too: its manifest ends nothing.
#[test]
fn a_link_below_a_member_can_be_a_member() {
    let run = |globs: &str, links: &[&str]| state_with_p(globs, links, &[]);
    assert_eq!(run(r#""p","p/*""#, &[]), StartsState::Read);
    assert_eq!(run(r#""p","p/*""#, &["p/x"]), NOT_COMPARED_STATE);
    assert_eq!(run(r#""p","p/x""#, &["p/x"]), NOT_COMPARED_STATE);
    assert_eq!(run(r#""p""#, &["p/x"]), StartsState::Read);
}

/// Patterns that are not read, links with the name of a file, and links whose
/// name is not UTF-8 ([`crate::parser::symlinks`] writes U+FFFD there).
#[test]
fn what_is_unusual_leaves_the_lockfile_in_doubt() {
    let run = |globs: &str, links: &[&str]| {
        state_with_p(&format!(r#""p",{globs}"#), links, &[]) == StartsState::Read
    };
    for globs in [
        r#""q/@(x|y)""#,
        r#""q/+(x)""#,
        r#""q/!(z)""#,
        r#""q/[xy]""#,
        r#""q/{x,y}""#,
        r#""q/@(a/b|x)""#,
        r#""q/*""#,
        r#""q/?""#,
        r#""q/**""#,
        r#""!!q/*""#,
        r#""/q/*""#,
        r#""r/../q/*""#,
        // npm drops an exclusion that a later entry matches.
        r#""q/*","!q/*","q/a""#,
        r#""q/*","!q/{x,a}","q/a""#,
        // Of an exclusion that is not read it is not known what it takes out.
        r#""q/*","!q/[z]""#,
    ] {
        assert!(!run(globs, &["q/x"]), "{globs}");
        // A link elsewhere is no reason to doubt.
        assert!(run(globs, &["docs/x"]), "{globs}");
    }
    for link in ["q/chart.js", "q/LICENSE", "q/\u{FFFD}", "q\u{FFFD}"] {
        let globs = if link.starts_with("q/") {
            r#""q/*""#
        } else {
            r#""*/x""#
        };
        assert!(!run(globs, &[link]), "{link}");
        assert!(run(r#""r/*""#, &[link]), "{link}");
    }
    // For npm this is `q/x`, and for others another name.
    assert!(!run(r#""q\\x""#, &["q/x"]));
    // An entry that is no text: the list is not read in full.
    assert!(!run("1", &["docs/x"]));
    // A way back over a link leads to where the link does.
    assert!(!run(r#""l/../q""#, &["l"]));
    // What is surely taken out is no member.
    assert!(run(r#""q/*","!q/x""#, &["q/x"]));
    assert!(run(r#""q/*","!q/x*""#, &["q/xy"]));
    // An exclusion of the folder says nothing of what lies below it.
    assert!(!run(r#""q/**","!q/x""#, &["q/x"]));
    assert!(run(r#""q/**","!q/**""#, &["q/x"]));
    // `*` takes in no name with a dot in front.
    assert!(run(r#""q/*""#, &["q/.x"]));
    assert!(!run(r#""q/.*""#, &["q/.x"]));
}

/// A `package.json` that is there and was not read: npm reads it.
#[test]
fn a_member_whose_manifest_is_not_read_leaves_the_lockfile_in_doubt() {
    let run = |unread: &[&str]| state_with_p(r#""p","q/*""#, &[], unread);
    assert_eq!(run(&[]), StartsState::Read);
    assert_eq!(run(&["q/x/package.json"]), NOT_COMPARED_STATE);
    assert_eq!(run(&["docs/x/package.json"]), StartsState::Read);
    assert_eq!(run(&["q/node_modules/x/package.json"]), StartsState::Read);
    // A pattern that is not read can mean it as well.
    let odd = |unread: &[&str]| state_with_p(r#""p","q/@(x|y)""#, &[], unread);
    assert_eq!(odd(&["q/x/package.json"]), NOT_COMPARED_STATE);
    assert_eq!(odd(&["docs/x/package.json"]), StartsState::Read);
    let given = |path: &'static str, bytes: &'static [u8]| {
        let all = with_p(r#""p","q/*""#);
        let mut files: Vec<(&str, &[u8])> = all.iter().map(|(p, t)| (*p, t.as_bytes())).collect();
        files.push((path, bytes));
        first_state(&files, &[], &[], "package-lock.json")
    };
    assert_eq!(
        given("q/x/package.json", b"{\"name\":\"\xff\"}"),
        NOT_COMPARED_STATE
    );
    assert_eq!(given("q/x/package.json", b"{"), NOT_COMPARED_STATE);
    assert_eq!(given("q/x/package.json", b"[]"), NOT_COMPARED_STATE);
    assert_eq!(given("docs/x/package.json", b"{"), StartsState::Read);
}

/// Of the files that are there and not read only a manifest or the file of a
/// pnpm workspace can be the workspace of the packages below it. Settings and
/// hooks beside it, of npm, pnpm or Rush, are none.
#[test]
fn a_setting_that_is_not_read_is_no_workspace_above() {
    let all = with_p(r#""p""#).map(|(path, text)| (format!("w/{path}"), text));
    let files: Vec<(&str, &[u8])> = all.iter().map(|(p, t)| (&**p, t.as_bytes())).collect();
    let run = |unread: &[&str]| first_state(&files, &[], unread, "w/package-lock.json");
    assert_eq!(run(&[]), StartsState::Read);
    for root in ["package.json", "pnpm-workspace.yaml"] {
        assert_eq!(run(&[root]), NOT_COMPARED_STATE, "{root}");
    }
    for other in [
        ".npmrc",
        ".npm-extension.cjs",
        "binding.gyp",
        ".pnpmfile.cjs",
        "rush.json",
        "common/config/rush/pnpm-config.json",
    ] {
        assert_eq!(run(&[other]), StartsState::Read, "{other}");
    }
}

/// Two workspaces in one repository: a link in one says nothing of the other.
#[test]
fn a_link_in_one_workspace_leaves_the_others_alone() {
    let mut files: Vec<(String, String)> = Vec::new();
    for dir in ["a", "b"] {
        // `{1..3}` is not read: whether a link is below it is what counts.
        for (path, text) in with_p(r#""p","q/*","s/{1..3}""#) {
            files.push((format!("{dir}/{path}"), text));
        }
    }
    let files: Vec<(&str, &[u8])> = files.iter().map(|(p, t)| (&**p, t.as_bytes())).collect();
    let run = |links: &[&str]| {
        ["a/package-lock.json", "b/package-lock.json"]
            .map(|at| first_state(&files, links, &[], at) == StartsState::Read)
    };
    assert_eq!(run(&[]), [true, true]);
    assert_eq!(run(&["docs/x"]), [true, true]);
    assert_eq!(run(&["a/q/x"]), [false, true]);
    assert_eq!(run(&["b/s/2"]), [true, false]);
    assert_eq!(run(&["b/r/x"]), [true, true]);
}

/// Each run has other keys for its hash maps, so what goes by their order
/// differs from one to the next.
#[test]
fn the_order_of_the_entries_decides_nothing() {
    for _ in 0..64 {
        let state = state_with_p(r#""p","gone","l/x""#, &["l"], &[]);
        assert_eq!(state, NOT_COMPARED_STATE);
    }
}

/// Links and patterns take as many steps as packages and patterns do, and
/// past the limit nothing is certain.
#[test]
fn comparing_links_is_capped() {
    let links: Vec<String> = (0..50).map(|i| format!("r/{i}")).collect();
    let links: Vec<&str> = links.iter().map(String::as_str).collect();
    let run = |links: &[&str]| state_with_p(r#""p","q/*/*/*""#, links, &[]);
    assert_eq!(run(&links), StartsState::Read);
    crate::globs::MOST.set(60);
    assert_eq!(run(&[]), StartsState::Read);
    assert_eq!(run(&links), NOT_COMPARED_STATE);
    crate::globs::MOST.set(usize::MAX);
}

/// What is installed is no member, whatever a glob can name: the search for
/// the workspace of a package ends at `node_modules`.
#[test]
fn what_is_installed_is_in_no_workspace() {
    let root = r#"{"workspaces":["q/**"]}"#;
    let x = r#"{"name":"x"}"#;
    let parent_of = |path: &str| {
        let out = parsed(&[("package.json", root), (path, x)], &[]);
        out.modules[1].parent
    };
    assert_eq!(parent_of("q/x/package.json"), Some(ModuleIdx(0)));
    assert_eq!(parent_of("q/node_modules/x/package.json"), None);
    let run = |unread: &str| state_with_p(r#""p","q/**""#, &[], &[unread]);
    assert_eq!(run("q/x/package.json"), NOT_COMPARED_STATE);
    assert_eq!(run("q/node_modules/x/package.json"), StartsState::Read);
}

/// The row of an entry with another name than the one that is asked for is of
/// that other package. What is known of where the first one is does not hold
/// for it.
#[test]
fn a_renamed_locked_row_leads_to_its_own_package() {
    use crate::model::Resolution;
    let root = r#"{"dependencies":{"a":"github:o/r"}}"#;
    let pending = |name: &str| -> Vec<(String, bool)> {
        let entry = format!(r#""node_modules/a":{{"name":"{name}","version":"1.2.0"}}"#);
        let lock = v3(&[&entry]);
        let files = [("package.json", root), ("package-lock.json", &lock)];
        let rows = parsed(&files, &[]).dependencies.into_iter();
        rows.map(|d| (d.coordinate.name, d.target == Resolution::Pending))
            .collect()
    };
    let row = |name: &str, pending| (name.to_string(), pending);
    assert_eq!(pending("a"), [row("a", false), row("a", false)]);
    assert_eq!(pending("real"), [row("a", false), row("real", true)]);
}

// ------------------------------------------------ what a text means to npm

/// The state of a project with this one dependency, and of one that has it
/// below another package, where `react` is locked in this version.
fn with_react(version: &str, spec: &str) -> [String; 2] {
    let react = format!(
        r#""node_modules/react":{{"version":"{version}","resolved":"https://r.example/react/-/react-{version}.tgz"}}"#
    );
    let own = format!(r#"{{"dependencies":{{"react":"{spec}"}}}}"#);
    let of_project = pair(&own, &v3(&[&format!(r#""":{own}"#), &react]));
    let own = format!(r#"{{"dependencies":{{"q":"1","react":"{version}"}}}}"#);
    let q =
        format!(r#""node_modules/q":{{"version":"1.0.0","dependencies":{{"react":"{spec}"}}}}"#);
    let below = pair(&own, &v3(&[&format!(r#""":{own}"#), &q, &react]));
    [of_project, below].map(|got| got.state("package.json"))
}

/// npm takes a pre-release for `*` and for nothing at all, and for no other
/// text that allows any version. Checked with `npm ci` of npm 10, 11 and 12.
#[test]
fn only_a_star_and_an_empty_text_take_a_prerelease() {
    for spec in [
        "*",
        "",
        " * ",
        "npm:react@*",
        "npm:react@",
        "npm:react",
        "^19.0.0-0",
    ] {
        let got = with_react("19.0.0-rc.1", spec);
        assert_eq!(got, ["read", "read"], "{spec:?}");
    }
    for spec in [
        "x",
        "X",
        " ",
        "x.x",
        "X.x.x",
        "*.*",
        "=*",
        "= *",
        "v*",
        ">=*",
        "^*",
        "~x",
        "* || 1",
        "* *",
        "||",
        ">=0",
        "npm:react@x",
        "npm:react@ ",
    ] {
        let got = with_react("19.0.0-rc.1", spec);
        assert_eq!(got, [STALE, NOT_COMPARED], "{spec:?}");
        // Any other version is fine.
        assert_eq!(with_react("19.0.0", spec), ["read", "read"], "{spec:?}");
    }
}

/// The same for an optional peer, which npm 10 looks at.
#[test]
fn an_optional_peer_takes_a_prerelease_for_a_star_alone() {
    let of = |spec: &str| {
        let own = r#"{"dependencies":{"q":"1","react":"19.0.0-rc.1"}}"#;
        let q = format!(
            r#""node_modules/q":{{"version":"1.0.0","peerDependencies":{{"react":"{spec}"}},"peerDependenciesMeta":{{"react":{{"optional":true}}}}}}"#
        );
        let react = r#""node_modules/react":{"version":"19.0.0-rc.1"}"#;
        pair(own, &v3(&[&format!(r#""":{own}"#), &q, react])).state("package.json")
    };
    assert_eq!(of("*"), "read");
    assert_eq!(of("x"), NOT_COMPARED);
}

/// A range that is written in an odd way is still a range. As a tag it would
/// agree with every version.
#[test]
fn a_range_is_not_taken_for_a_tag() {
    for (spec, fits, other) in [
        ("==1", "1.2.0", "3.0.0"),
        ("^=2", "2.1.0", "3.0.0"),
        ("v 1", "1.2.0", "3.0.0"),
        ("^ 1", "1.2.0", "3.0.0"),
        // npm leaves out a part with a comma at its end.
        ("^1, >=3", "3.0.0", "1.2.0"),
        ("1 -2", "1.2.0", "2.0.0"),
    ] {
        assert_eq!(with_react(fits, spec), ["read", "read"], "{spec}");
        assert_eq!(with_react(other, spec), [STALE, NOT_COMPARED], "{spec}");
        // As a new text beside the old one.
        let own = |spec: &str| format!(r#"{{"dependencies":{{"react":"{spec}"}}}}"#);
        let react = format!(r#""node_modules/react":{{"version":"{fits}"}}"#);
        let lock = v3(&[&format!(r#""":{}"#, own(fits)), &react]);
        assert_eq!(
            pair(&own(spec), &lock).state("package.json"),
            "read",
            "{spec}"
        );
    }
    // These are tags.
    for spec in ["latest", "V1", "1.x.0", "1.0.0."] {
        assert_eq!(with_react("3.0.0", spec), ["read", "read"], "{spec}");
    }
    // npm refuses these, or takes them for a file.
    for spec in ["^1,>=1", "a b", " npm:react@3", "react.tgz", ".5", "a.TAR"] {
        assert_eq!(
            with_react("3.0.0", spec),
            [NOT_COMPARED, NOT_COMPARED],
            "{spec}"
        );
    }
}

/// npm reads a range in an odd form after `npm:` too. The rows do not know the
/// form, so the module is not read, and the lockfile is not out of date either.
/// With blanks before the `npm:` npm refuses the text.
#[test]
fn an_alias_with_a_range_that_the_rows_do_not_know_is_not_compared() {
    for spec in ["npm:react@==1", "npm:react@^1, >=1"] {
        let got = with_react("1.2.0", spec);
        assert_eq!(got, [NOT_COMPARED, NOT_COMPARED], "{spec}");
        let own = |spec: &str| format!(r#"{{"dependencies":{{"react":"{spec}"}}}}"#);
        let react = r#""node_modules/react":{"version":"1.2.0"}"#;
        let lock = v3(&[&format!(r#""":{}"#, own("1.2.0")), react]);
        let moved = pair(&own(spec), &lock).state("package.json");
        assert_eq!(moved, NOT_COMPARED, "{spec}");
        let of_member = on_a_member(false, "npm:b@^1.0.0", spec, r#""version":"1.0.0""#);
        assert_eq!(of_member, NOT_COMPARED, "{spec}");
    }
}

/// Texts that were put together at random, with what npm 10, 11 and 12 say.
#[test]
fn a_text_means_what_it_means_to_npm() {
    let all: Vec<[String; 3]> =
        serde_json::from_str(include_str!("../../fixtures/npm-ranges.json")).unwrap();
    assert_eq!(all.len(), 600);
    let entries: Vec<LockEntry> = all
        .iter()
        .map(|[_, version, _]| LockEntry {
            name: "react".into(),
            version: version.clone(),
            ..LockEntry::default()
        })
        .collect();
    let mut ranges = Ranges::new(Ecosystem::Npm, all.len(), &LockCaps::DEFAULT);
    for ([text, version, want], e) in all.iter().zip(&entries) {
        let got = fit(
            "react",
            &Text::of(text),
            e,
            Some("https://r.example"),
            &mut ranges,
        );
        let got = match got {
            Fit::Inside => "in",
            Fit::Outside => "out",
            Fit::Tag => "tag",
            Fit::Unknown => "unclear",
        };
        assert_eq!(got, want, "{text:?} and {version}");
    }
}

/// Ranges of npm are read twice: here in npm's loose way, and by
/// [`crate::version`], which knows fewer texts and says so. Where both have an
/// answer it is the same one, but for `*`: that npm takes any version for it is
/// a rule of the lockfile and not of ranges.
#[test]
fn the_two_readers_of_npm_ranges_do_not_contradict_each_other() {
    let all: Vec<[String; 3]> =
        serde_json::from_str(include_str!("../../fixtures/npm-ranges.json")).unwrap();
    let mut both = 0;
    for [text, version, want] in &all {
        let range = crate::version::parse_range(Ecosystem::Npm, text);
        let v = crate::version::Version::parse(Ecosystem::Npm, version);
        let Some(got) = range.zip(v).and_then(|(r, v)| r.admits(&v)) else {
            continue;
        };
        if text.trim() == "*" {
            continue;
        }
        both += 1;
        let got = if got { "in" } else { "out" };
        assert_eq!(got, want, "{text:?} and {version}");
    }
    assert!(both > 50, "{both}");
}

/// Neither reader settles a range that ends above the largest number of npm,
/// nor tells apart two numbers that are one to it.
#[test]
fn both_readers_of_npm_ranges_leave_the_largest_numbers_open() {
    use crate::facts::locks::npm::semver::{Meaning, Version};
    use crate::version::parse_range;
    for text in [
        "^9007199254740991.0.0",
        "~1.9007199254740991.0",
        ">9007199254740991",
        "1.0.0 || ^9007199254740991.0.0",
        ">2.0.0 <1.0.0 ^9007199254740991.0.0",
    ] {
        assert!(parse_range(Ecosystem::Npm, text).is_none(), "{text}");
        assert!(matches!(Meaning::of(text), Meaning::Unclear), "{text}");
    }
    let (one, other) = ("1.0.0-9007199254740992", "1.0.0-9007199254740993");
    let read = |v| crate::version::Version::parse(Ecosystem::Npm, v).unwrap();
    assert_eq!(read(one).order(&read(other)), None);
    assert!(Version::parse(one).is_none() && Version::parse(other).is_none());
}

/// `#semver:*` of a git address leaves pre-releases out as well.
#[test]
fn a_star_after_a_git_address_takes_no_prerelease() {
    let git = "git+ssh://git@host.example/o/x.git";
    let of = |version: &str| {
        let x = format!(r#""version":"{version}","resolved":"{git}#0123""#);
        shared(&format!("{git}#semver:*"), &x, "*")
    };
    assert_eq!(of("1.0.0"), "read");
    assert_eq!(of("1.0.0-rc.1"), NOT_COMPARED);
}

// ---------------------------------------- what an address says of a version

const NOT_CONFIRMED: &str = "partial version_not_confirmed";

/// The state of a project with one package under `key`, with these fields, and
/// that of the lockfile's entries.
fn from_address(key: &str, spec: &str, fields: &str) -> [String; 2] {
    let own = format!(r#"{{"dependencies":{{"{key}":"{spec}"}}}}"#);
    let entry = format!(r#""node_modules/{key}":{{{fields}}}"#);
    let got = pair(&own, &v3(&[&format!(r#""":{own}"#), &entry]));
    let status = match &got.0.locks[0].content {
        LockContent::Graph(g) => g.status(),
        other => panic!("{other:?}"),
    };
    assert_eq!(status.entries_reason(), status.edges_reason());
    let reason = status.entries_reason().map_or("-", LockReason::as_str);
    let entries = format!("{} {reason}", status.entries_state().as_str());
    [got.state("package.json"), entries]
}

/// npm installs what is at the address. Checked with npm 10, 11 and 12: with
/// `version` 4.17.21 and the address of 4.17.20 they install 4.17.20. If the
/// `integrity` of 4.17.21 is still there they refuse, or install 4.17.21 if
/// that is in their cache.
#[test]
fn an_address_of_another_version_is_not_read() {
    let wrong = [NOT_CONFIRMED, "partial address_mismatch"];
    for (key, name, at, state) in [
        (
            "lodash",
            "",
            "lodash/-/lodash-4.17.21.tgz",
            ["read", "read -"],
        ),
        ("lodash", "", "lodash/-/lodash-4.17.20.tgz", wrong),
        ("lodash", "", "lodash/-/lodash-4.17.21-rc.1.tgz", wrong),
        ("lodash", "", "lodash/-/lodash-4.17.210.tgz", wrong),
        ("lodash", "", "underscore/-/underscore-4.17.21.tgz", wrong),
        ("lodash", "", "lodash/-/underscore-4.17.21.tgz", wrong),
        ("lodash", "", "underscore/-/lodash-4.17.21.tgz", wrong),
        ("lodash", "", "@evil/lodash/-/lodash-4.17.21.tgz", wrong),
        ("@s/a", "", "@s/a/-/a-4.17.21.tgz", ["read", "read -"]),
        ("@s/a", "", "@s%2fa/-/a-4.17.21.tgz", ["read", "read -"]),
        ("@s/a", "", "@s/a/-/a-4.17.20.tgz", wrong),
        ("@s/a", "", "@t/a/-/a-4.17.21.tgz", wrong),
        ("@s/a", "", "a/-/a-4.17.21.tgz", wrong),
        // An alias: the address has the name of the package.
        (
            "alias",
            "real",
            "real/-/real-4.17.21.tgz",
            ["read", "read -"],
        ),
        ("alias", "real", "real/-/real-4.17.20.tgz", wrong),
        ("alias", "real", "alias/-/alias-4.17.21.tgz", wrong),
        ("alias", "@s/a", "@s/a/-/a-4.17.21.tgz", ["read", "read -"]),
        ("alias", "@s/a", "@s/a/-/a-4.17.20.tgz", wrong),
    ] {
        let spec = match name {
            "" => "^4.0.0".to_string(),
            name => format!("npm:{name}@^4.0.0"),
        };
        let name = match name {
            "" => String::new(),
            name => format!(r#""name":"{name}","#),
        };
        for host in ["https://registry.npmjs.org", "http://m.example:80/x/@y/npm"] {
            for integrity in ["", r#","integrity":"sha512-AAAA""#] {
                let fields =
                    format!(r#"{name}"version":"4.17.21","resolved":"{host}/{at}"{integrity}"#);
                assert_eq!(
                    from_address(key, &spec, &fields),
                    state,
                    "{key} {host}/{at}"
                );
            }
        }
    }
    // npm asks the registry for the version then.
    let none = from_address("lodash", "4", r#""version":"4.17.21""#);
    assert_eq!(none, ["read", "read -"]);
}

/// Mirrors and private registries have other forms. Where name and version are
/// in it they are compared. Where they are not, the entries are what the file
/// says, and who uses one is told that nothing confirms its version.
#[test]
fn an_address_in_another_form_says_what_it_can() {
    let of = |key: &str, address: &str| {
        let fields = format!(r#""version":"1.2.0","resolved":"{address}""#);
        from_address(key, "1", &fields)
    };
    for (key, address) in [
        (
            "@s/a",
            "https://gitlab.example/api/v4/projects/1/packages/npm/@s/a/-/@s/a-1.2.0.tgz",
        ),
        (
            "@s/a",
            "https://git.example/api/packages/o/npm/%40s%2Fa/-/1.2.0/a-1.2.0.tgz",
        ),
        (
            "@s/a",
            "https://npm.pkg.github.com/download/@s/a/1.2.0/0123456789abcdef",
        ),
        (
            "a",
            "https://registry.npm.taobao.org/a/download/a-1.2.0.tgz?cache=0&other=x",
        ),
        (
            "@s/a",
            "https://registry.nlark.com/@s/a/download/@s/a-1.2.0.tgz",
        ),
        ("@jsr/s__a", "https://npm.jsr.io/~/11/@jsr/s__a/1.2.0.tgz"),
        (
            "a",
            "https://user:pass@art.example/artifactory/api/npm/npm/a/-/a-1.2.0.tgz#0123",
        ),
    ] {
        assert_eq!(of(key, address), ["read", "read -"], "{address}");
        let other = address.replace("1.2.0", "1.3.0");
        assert_eq!(of(key, &other)[0], NOT_CONFIRMED, "{other}");
    }
    for address in [
        "https://cdn.example/blobs/0123456789abcdef",
        "https://cdn.example/a.tgz",
        "https://cdn.example/a-1.2.0.tgz",
        "https://cdn.example/?p=/a/-/a-1.2.0.tgz",
        "https://cdn.example",
        "nonsense",
    ] {
        assert_eq!(of("a", address), [NOT_CONFIRMED, "read -"], "{address}");
    }
    // One that is asked for by its address is what is there.
    let url = "https://cdn.example/a.tgz";
    let fields = format!(r#""version":"1.2.0","resolved":"{url}""#);
    assert_eq!(from_address("a", url, &fields), ["read", "read -"]);
    let url = "https://r.example/a/-/a-1.3.0.tgz";
    let fields = format!(r#""version":"1.2.0","resolved":"{url}""#);
    assert_eq!(from_address("a", url, &fields)[0], NOT_CONFIRMED);
}

#[test]
fn a_version_1_address_of_another_version_is_not_read() {
    let own = r#"{"dependencies":{"a":"^1.0.0"}}"#;
    let of = |version: &str, at: &str| {
        let a = format!(r#""a":{{"version":"{version}","resolved":"https://r.example/{at}"}}"#);
        state_v1(own, &a)
    };
    assert_eq!(of("1.2.0", "a/-/a-1.2.0.tgz"), V1_AGREES);
    assert_eq!(of("1.2.0", "a/-/a-1.1.0.tgz"), NOT_CONFIRMED);
    assert_eq!(of("1.2.0", "a.tgz"), NOT_CONFIRMED);
    let alias = r#"{"dependencies":{"a":"npm:b@1"}}"#;
    for (at, state) in [
        ("b/-/b-1.2.0.tgz", V1_AGREES),
        ("a/-/a-1.2.0.tgz", NOT_CONFIRMED),
    ] {
        let a = format!(r#""a":{{"version":"npm:b@1.2.0","resolved":"https://r.example/{at}"}}"#);
        assert_eq!(state_v1(alias, &a), state, "{at}");
    }
}

/// npm can refuse the whole file for an address of another version, so nobody
/// who shares the file is read. One that does not tell is said to those who
/// reach it.
#[test]
fn an_address_counts_for_whom_it_concerns() {
    let of = |address: &str| {
        let root = r#"{"workspaces":["p/*"],"dependencies":{"b":"1"}}"#;
        let m = r#"{"name":"m","dependencies":{"a":"1"}}"#;
        let a = format!(r#""node_modules/a":{{"version":"1.2.0","resolved":"{address}"}}"#);
        let lock = v3(&[
            &format!(r#""":{root}"#),
            &format!(r#""p/m":{m}"#),
            r#""node_modules/m":{"resolved":"p/m","link":true}"#,
            r#""node_modules/b":{"version":"1.0.0"}"#,
            &a,
        ]);
        let files = [
            ("package.json", root),
            ("p/m/package.json", m),
            ("package-lock.json", &lock),
        ];
        let got = join(&files);
        [got.state("package.json"), got.state("p/m/package.json")]
    };
    assert_eq!(of("https://r.example/a/-/a-1.2.0.tgz"), ["read", "read"]);
    assert_eq!(
        of("https://r.example/a/-/a-1.1.0.tgz"),
        [NOT_CONFIRMED, NOT_CONFIRMED]
    );
    assert_eq!(of("https://r.example/0123"), ["read", NOT_CONFIRMED]);
}

/// The bytes of addresses that are gone through for `users` packages that all
/// ask for `x` with `spec`, which was fetched from a long address.
fn bytes_read(users: usize, spec: &str, start: &str, end: &str) -> usize {
    let long = format!("{start}{}{end}", "a".repeat(LONG));
    let names: Vec<String> = (0..users).map(|i| format!(r#""q{i}":"1""#)).collect();
    // The project has a copy of its own that fits.
    let own = format!(r#"{{"dependencies":{{{}}}}}"#, names.join(","));
    let mut packages = vec![format!(r#""":{own}"#)];
    for i in 0..users {
        packages.push(format!(
            r#""node_modules/q{i}":{{"version":"1.0.0","dependencies":{{"x":"{spec}"}}}}"#
        ));
    }
    packages.push(format!(
        r#""node_modules/x":{{"version":"1.0.0","resolved":"{long}"}}"#
    ));
    let packages: Vec<&str> = packages.iter().map(String::as_str).collect();
    let lock = v3(&packages);
    BYTES_READ.set(0);
    pair(&own, &lock);
    BYTES_READ.get()
}

const LONG: usize = 10_000;

/// The same for members that ask for a version that is not there.
fn bytes_read_for_members(users: usize) -> usize {
    let root = r#"{"workspaces":["p/*"]}"#.to_string();
    let mut packages = vec![format!(r#""":{root}"#)];
    let mut files = vec![("package.json".to_string(), root)];
    for i in 0..users {
        let own = format!(r#"{{"name":"m{i}","dependencies":{{"x":"^2"}}}}"#);
        packages.push(format!(r#""p/m{i}":{own}"#));
        packages.push(format!(
            r#""node_modules/m{i}":{{"resolved":"p/m{i}","link":true}}"#
        ));
        files.push((format!("p/m{i}/package.json"), own));
    }
    let long = "a".repeat(LONG);
    packages.push(format!(
        r#""node_modules/x":{{"version":"1.0.0","resolved":"https://r.example/{long}"}}"#
    ));
    let packages: Vec<&str> = packages.iter().map(String::as_str).collect();
    files.push(("package-lock.json".to_string(), v3(&packages)));
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (&p[..], &t[..])).collect();
    BYTES_READ.set(0);
    join(&files);
    BYTES_READ.get()
}

/// One long address can have many who lead to it. It is gone through a few
/// times, and not once for each.
#[test]
fn a_long_address_is_read_once_however_many_lead_to_it() {
    let git = "git+ssh://git@host.example/o/";
    let one = [
        bytes_read(1, "https://h.example/x", "https://h.example/", ""),
        bytes_read(1, "git+ssh://git@h.example/x", git, ".git#0123"),
        bytes_read_for_members(1),
    ];
    let many = [
        bytes_read(200, "https://h.example/x", "https://h.example/", ""),
        bytes_read(200, "git+ssh://git@h.example/x", git, ".git#0123"),
        bytes_read_for_members(200),
    ];
    for (one, many) in one.into_iter().zip(many) {
        assert!((LONG..8 * LONG).contains(&one), "{one}");
        // What is added are the texts of those who ask, which are short.
        assert!(many < one + 200 * 100, "{many} after {one}");
    }
}

/// The form of GitHub has a hash in the place of the file, so only what stands
/// before it names the package.
#[test]
fn the_name_counts_in_an_address_with_a_hash() {
    let of = |key: &str, at: &str| {
        let address = format!("https://npm.pkg.github.com/download/{at}/0123456789abcdef");
        let fields = format!(r#""version":"1.2.0","resolved":"{address}""#);
        from_address(key, "1", &fields)
    };
    let wrong = [NOT_CONFIRMED, "partial address_mismatch"];
    for (key, at, state) in [
        ("@s/a", "@s/a/1.2.0", ["read", "read -"]),
        ("@s/a", "@s/b/1.2.0", wrong),
        ("@s/a", "@t/a/1.2.0", wrong),
        ("a", "a/1.2.0", ["read", "read -"]),
        ("a", "b/1.2.0", wrong),
        ("a", "@s/a/1.2.0", wrong),
    ] {
        assert_eq!(of(key, at), state, "{key} {at}");
    }
}

/// In the name of a file a version is looked for after so many hyphens and no
/// more: nobody has a longer name, and each takes a look at the rest.
#[test]
fn a_version_is_looked_for_after_so_many_hyphens() {
    let of = |hyphens: usize| {
        let file = format!("{}b-1.3.0", "b-".repeat(hyphens - 1));
        let fields = format!(r#""version":"1.2.0","resolved":"https://r.example/a/-/{file}.tgz""#);
        from_address("a", "1", &fields)[1].clone()
    };
    assert_eq!(of(1), "partial address_mismatch");
    assert_eq!(of(32), "partial address_mismatch");
    assert_eq!(of(33), "read -");
}

/// Without an address npm asks the registry for the version. If the checksum is
/// that of another one it refuses the whole file, for whoever shares it.
/// Checked with npm 10, 11 and 12.
#[test]
fn a_checksum_without_an_address_confirms_nothing() {
    let of = |a: &str| {
        let root = r#"{"workspaces":["p/*"],"dependencies":{"b":"1"}}"#;
        let m = r#"{"name":"m","dependencies":{"a":"1"}}"#;
        let lock = v3(&[
            &format!(r#""":{root}"#),
            &format!(r#""p/m":{m}"#),
            r#""node_modules/m":{"resolved":"p/m","link":true}"#,
            r#""node_modules/b":{"version":"1.0.0"}"#,
            &format!(r#""node_modules/a":{{"version":"1.2.0"{a}}}"#),
        ]);
        let files = [
            ("package.json", root),
            ("p/m/package.json", m),
            ("package-lock.json", &lock),
        ];
        let got = join(&files);
        [got.state("package.json"), got.state("p/m/package.json")]
    };
    let read = ["read", "read"];
    let not = [NOT_CONFIRMED, NOT_CONFIRMED];
    let address = r#""resolved":"https://r.example/a/-/a-1.2.0.tgz""#;
    for (a, state) in [
        (String::new(), read),
        (r#","integrity":"sha512-AAAA""#.into(), not),
        (r#","resolved":false,"integrity":"sha512-AAAA""#.into(), not),
        (r#","integrity":"""#.into(), read),
        (format!(r#",{address},"integrity":"sha512-AAAA""#), read),
        (format!(",{address}"), read),
    ] {
        assert_eq!(of(&a), state, "{a}");
    }
    // The same in version 1.
    let own = r#"{"dependencies":{"a":"1"}}"#;
    let v1 = |a: &str| state_v1(own, &format!(r#""a":{{"version":"1.2.0"{a}}}"#));
    assert_eq!(v1(""), V1_AGREES);
    assert_eq!(v1(r#","integrity":"sha512-AAAA""#), NOT_CONFIRMED);
}

/// Two packages do not have one checksum. npm takes what has it from its cache,
/// so that one of the two becomes the other.
#[test]
fn two_packages_with_one_checksum_are_not_read() {
    let of = |second: &str, sum: &str| {
        let own = r#"{"dependencies":{"a":"1","b":"1"}}"#;
        let entry = |key: &str, name: &str, version: &str, sum: &str| {
            format!(
                r#""node_modules/{key}":{{"name":"{name}","version":"{version}","resolved":"https://r.example/{name}/-/{name}-{version}.tgz","integrity":"sha512-{sum}"}}"#
            )
        };
        let (name, version) = second.split_once('@').unwrap();
        let got = pair(
            own,
            &v3(&[
                &format!(r#""":{own}"#),
                &entry("a", "a", "1.0.0", "AAAA"),
                &entry("b", "b", "1.0.0", "BBBB"),
                &entry("a/node_modules/c", name, version, sum),
            ]),
        );
        let state = got.state("package.json");
        match &got.0.locks[0].content {
            LockContent::Graph(g) => {
                let reason = g.status().entries_reason();
                let reason = reason.map_or("-", LockReason::as_str);
                (state == NOT_CONFIRMED, reason.to_string())
            }
            other => panic!("{other:?}"),
        }
    };
    let wrong = (true, "address_mismatch".to_string());
    assert_eq!(of("c@1.0.0", "CCCC"), (false, "-".into()));
    assert_eq!(of("c@1.0.0", "AAAA"), wrong.clone());
    assert_eq!(of("a@1.1.0", "AAAA"), wrong);
    // The same package at another place.
    assert_eq!(of("a@1.0.0", "AAAA"), (false, "-".into()));
}

/// The checksum of a package from git counts for nothing: npm takes the commit
/// for what it is and passes over it. Checked with npm 10, 11 and 12, which
/// also install both of two with the same one.
#[test]
fn the_checksum_of_a_package_from_git_is_passed_over() {
    let own = r#"{"dependencies":{"a":"git+https://h.example/o/a.git","b":"git+https://h.example/o/b.git"}}"#;
    let entry = |name: &str, sum: &str| {
        format!(
            r#""node_modules/{name}":{{"version":"1.0.0","resolved":"git+https://h.example/o/{name}.git#0123","integrity":"sha512-{sum}"}}"#
        )
    };
    for sum in ["AAAA", "BBBB"] {
        let root = format!(r#""":{own}"#);
        let got = pair(own, &v3(&[&root, &entry("a", "AAAA"), &entry("b", sum)]));
        assert_eq!(got.state("package.json"), "read", "{sum}");
        let LockContent::Graph(g) = &got.0.locks[0].content else {
            panic!("no graph");
        };
        assert_eq!(g.status().entries_reason(), None, "{sum}");
    }
}

// ----------------------------------- what npm 12 changes a package with

/// The states of a project and of its member, with these fields in the
/// manifest of each and in the lockfile, and these files beside.
fn with_npm_12(root: &str, member: &str, own: &str, x: &str, more: &[&str]) -> [String; 2] {
    let of_root = r#""workspaces":["p/*"],"dependencies":{"x":"1"}"#;
    let of_member = r#""name":"m","dependencies":{"x":"1"}"#;
    let lock = v3(&[
        &format!(r#""":{{{of_root}{own}}}"#),
        &format!(r#""p/m":{{{of_member}}}"#),
        r#""node_modules/m":{"resolved":"p/m","link":true}"#,
        &format!(r#""node_modules/x":{{"version":"1.0.0"{x}}}"#),
    ]);
    let (root, member) = (
        format!("{{{of_root}{root}}}"),
        format!("{{{of_member}{member}}}"),
    );
    let mut files = vec![
        ("package.json", &root[..]),
        ("p/m/package.json", &member),
        ("package-lock.json", &lock),
    ];
    files.extend(more.iter().map(|path| (*path, "")));
    let got = join(&files);
    [got.state("package.json"), got.state("p/m/package.json")]
}

/// npm 12 can change what packages ask for, and what is in them. It notes that
/// in a lockfile of version 4, and `npm ci` refuses one of version 2 or 3 if
/// the project has something that it does not note. Older versions of npm know
/// none of that. Each was tried with npm 10.9, 11.21 and 12.2.
#[test]
fn a_project_that_npm_12_changes_is_not_read() {
    let read = ["read", "read"];
    let not = [NOT_COMPARED, NOT_COMPARED];
    let rules = r#"{"x":{"dependencies":{"y":"1"}}}"#;
    for (value, extensions, patches) in [
        ("{}", not, read),
        ("null", not, read),
        ("[]", not, read),
        (r#""""#, not, read),
        (rules, not, not),
    ] {
        let root = |key: &str| with_npm_12(&format!(r#","{key}":{value}"#), "", "", "", &[]);
        assert_eq!(root("packageExtensions"), extensions, "{value}");
        assert_eq!(root("patchedDependencies"), patches, "{value}");
        // npm passes over the first in a member and refuses the other one.
        let member = |key: &str| with_npm_12("", &format!(r#","{key}":{value}"#), "", "", &[]);
        assert_eq!(member("packageExtensions"), read, "{value}");
        assert_eq!(member("patchedDependencies"), patches, "{value}");
    }
    for (file, state) in [
        (".npm-extension.cjs", not),
        (".npm-extension.mjs", not),
        (".npm-extension.js", read),
        ("p/m/.npm-extension.cjs", read),
        ("q/.npm-extension.cjs", read),
    ] {
        assert_eq!(with_npm_12("", "", "", "", &[file]), state, "{file}");
    }
}

/// The marks of such a change count too: npm 12 refuses them in a file of
/// version 2 or 3 if the project has nothing that made them.
#[test]
fn a_mark_of_npm_12_leaves_a_lockfile_in_doubt() {
    let not = [NOT_COMPARED, NOT_COMPARED];
    for key in ["packageExtensionsHash", "npmExtensionHash"] {
        let own = format!(r#","{key}":"sha512-AAAA""#);
        assert_eq!(with_npm_12("", "", &own, "", &[]), not, "{key}");
    }
    for key in ["patched", "packageExtensionsApplied", "npmExtensionApplied"] {
        let x = format!(r#","{key}":{{"path":"p"}}"#);
        assert_eq!(with_npm_12("", "", "", &x, &[]), not, "{key}");
    }
    let other = r#","license":"MIT""#;
    assert_eq!(with_npm_12("", "", other, other, &[]), ["read", "read"]);
}

/// A folder of that name, here a submodule, or a link counts as such a file:
/// npm cannot read the one and follows the other.
#[test]
fn a_file_of_npm_12_counts_by_its_name() {
    let own = r#"{"dependencies":{"x":"1"}}"#;
    let lock = v3(&[
        &format!(r#""":{own}"#),
        r#""node_modules/x":{"version":"1.0.0"}"#,
    ]);
    let of = |gitlink: Option<&str>| {
        let entries = [
            (lanternfish_core::EntryMode::Regular, "package.json"),
            (lanternfish_core::EntryMode::Symlink, ".npm-extension.cjs"),
        ]
        .map(|(mode, path)| lanternfish_core::TreeEntry {
            mode,
            oid: "0".into(),
            size: Some(1),
            path: path.as_bytes().to_vec(),
        });
        let group = crate::ParserGroup::Js;
        let found = crate::parser::unread_manifests(group, &entries, ["package.json"]);
        assert_eq!(found, [".npm-extension.cjs"]);
        let unread = if gitlink.is_some() { Vec::new() } else { found };
        let gitlinks: Vec<crate::parser::Gitlink> = gitlink
            .iter()
            .map(|path| crate::parser::Gitlink {
                path: (*path).into(),
                is_text: true,
                commit: "0".into(),
            })
            .collect();
        let files =
            [("package.json", own), ("package-lock.json", &lock)].map(|(path, text)| SourceFile {
                path: path.into(),
                blob_oid: path.into(),
                kind: crate::parser::FileKind::Manifest,
                bytes: text.into(),
            });
        let out = crate::EcosystemParser::parse(
            &crate::js::JsParser,
            &crate::ParseInput {
                snapshot: &crate::SnapshotId {
                    repo_id: "acme/app".into(),
                    ref_name: "refs/heads/main".into(),
                    commit: "c1".into(),
                },
                files: &files,
                unread: &unread,
                gitlinks: &gitlinks,
                symlinks: &[],
                superproject_url: "https://example.test/x.git",
                limits: &Limits::DEFAULT,
            },
        );
        out.locks[0].modules[0].state
    };
    assert_eq!(of(None), super::NOT_COMPARED);
    assert_eq!(of(Some(".npm-extension.mjs")), super::NOT_COMPARED);
    assert_eq!(of(Some("other")), StartsState::Read);
}

// -------------------------------------------- what comes in an archive

/// npm takes a copy in the folder of a member for one that came with it if the
/// member has `bundleDependencies`, and `npm ci` does not install it. One
/// further up is installed, and so is what the project itself names. Checked
/// with npm 10, 11 and 12.
#[test]
fn a_copy_in_the_folder_of_a_member_that_bundles_is_not_read() {
    let of = |at: &str, bundles: &str| {
        let root = r#"{"workspaces":["p/*"],"dependencies":{"b":"1"}}"#;
        let own = r#"{"name":"m","dependencies":{"a":"1"}}"#;
        let m = own.replace("{\"name\"", &format!("{{{bundles}\"name\""));
        let lock = v3(&[
            &format!(r#""":{root}"#),
            &format!(r#""p/m":{own}"#),
            r#""node_modules/m":{"resolved":"p/m","link":true}"#,
            r#""node_modules/b":{"version":"1.0.0"}"#,
            &format!(r#""{at}node_modules/a":{{"version":"1.2.0","dependencies":{{"c":"1"}}}}"#),
            &format!(r#""{at}node_modules/a/node_modules/c":{{"version":"1.0.0"}}"#),
        ]);
        let files = [
            ("package.json", root),
            ("p/m/package.json", &m),
            ("package-lock.json", &lock),
        ];
        let got = join(&files);
        [got.state("package.json"), got.state("p/m/package.json")]
    };
    let names = r#""bundleDependencies":["a"],"#;
    assert_eq!(of("p/m/", ""), ["read", "read"]);
    assert_eq!(of("p/m/", names), ["read", NOT_COMPARED]);
    assert_eq!(of("", names), ["read", "read"]);
    // The project installs what it names itself.
    let own = r#"{"dependencies":{"a":"1"},"bundleDependencies":["a"]}"#;
    let lock = v3(&[
        &format!(r#""":{own}"#),
        r#""node_modules/a":{"version":"1.2.0","inBundle":true}"#,
    ]);
    assert_eq!(pair(own, &lock).state("package.json"), "read");
}

/// Also what lies below such a copy, here for the project that has a link to
/// it. The copies in the folder of another member are installed.
#[test]
fn a_copy_below_one_in_the_folder_of_a_member_that_bundles_is_not_read() {
    let of = |bundles: &str| {
        let root = r#"{"workspaces":["p/*"],"dependencies":{"c":"1"}}"#;
        let own = r#"{"name":"m","dependencies":{"a":"1"}}"#;
        let m = own.replace("{\"name\"", &format!("{{{bundles}\"name\""));
        let lock = v3(&[
            &format!(r#""":{root}"#),
            &format!(r#""p/m":{own}"#),
            r#""node_modules/m":{"resolved":"p/m","link":true}"#,
            r#""node_modules/c":{"resolved":"p/m/node_modules/a/node_modules/c","link":true}"#,
            r#""p/m/node_modules/a":{"version":"1.2.0","dependencies":{"c":"1"}}"#,
            r#""p/m/node_modules/a/node_modules/c":{"version":"1.0.0"}"#,
        ]);
        let files = [
            ("package.json", root),
            ("p/m/package.json", &m),
            ("package-lock.json", &lock),
        ];
        let got = join(&files);
        [got.state("package.json"), got.state("p/m/package.json")]
    };
    assert_eq!(of(""), ["read", "read"]);
    assert_eq!(
        of(r#""bundleDependencies":["a"],"#),
        [NOT_COMPARED, NOT_COMPARED]
    );
}

// ------------------------------- what depends on the version of npm

/// The state of a project that needs `x`, which needs `y`, with what follows
/// in its manifest, and these texts for what is asked for and where it is from.
fn by_version(more: &str, npmrc: &str, x: [&str; 2], y: [&str; 2]) -> String {
    let own = format!(r#""dependencies":{{"x":"{}"}}"#, x[0]);
    let lock = v3(&[
        &format!(r#""":{{{own}}}"#),
        &format!(
            r#""node_modules/x":{{"version":"1.0.0","resolved":"{}","dependencies":{{"y":"{}"}}}}"#,
            x[1], y[0]
        ),
        &format!(
            r#""node_modules/y":{{"version":"1.0.0","resolved":"{}"}}"#,
            y[1]
        ),
    ]);
    join_as_it_is(&[
        ("package.json", &format!("{{{own}{more}}}")),
        ("package-lock.json", &lock),
        (".npmrc", npmrc),
        // Only the one of the project counts.
        (
            "p/.npmrc",
            "allow-git=all\nallow-remote=all\nextension-file=x.cjs",
        ),
    ])
    .state("package.json")
}

const X: [&str; 2] = ["1", "https://registry.npmjs.org/x/-/x-1.0.0.tgz"];
const Y: [&str; 2] = ["1", "https://registry.npmjs.org/y/-/y-1.0.0.tgz"];

/// npm 12 fetches nothing from a git repository or from an address outside the
/// registry unless `.npmrc` allows it, and `npm ci` fails. npm 10 and 11 do.
/// Each was tried with npm 10.9.11, 11.21.3 and 12.2.3.
#[test]
fn what_only_older_versions_of_npm_fetch_is_not_read() {
    let git = [
        "git+https://git.example/o/r.git",
        "git+https://git.example/o/r.git#0123",
    ];
    let url = ["https://h.example/a.tgz", "https://h.example/a.tgz"];
    let elsewhere = |name: &str| format!("https://mirror.example/{name}/-/{name}-1.0.0.tgz");
    let (x, y) = (elsewhere("x"), elsewhere("y"));
    let state = |npmrc: &str, x: [&str; 2], y: [&str; 2]| by_version("", npmrc, x, y);
    assert_eq!(state("", X, Y), "read");
    for (key, x, y) in [
        ("allow-git", git, git),
        ("allow-remote", url, url),
        ("allow-remote", ["1", &x], ["1", &y]),
    ] {
        let set = |value: &str| format!("{key}={value}");
        let other = if key == "allow-git" {
            "allow-remote=all"
        } else {
            "allow-git=all"
        };
        for npmrc in ["", &set("none"), &set("${X}"), other] {
            assert_eq!(state(npmrc, x, Y), BY_NPM, "{npmrc} {x:?}");
            assert_eq!(state(npmrc, X, y), BY_NPM, "{npmrc} {y:?}");
        }
        assert_eq!(state(&set("all"), x, y), "read", "{x:?}");
        // What a package asks for that is not of the repository.
        assert_eq!(state(&set("root"), x, Y), "read", "{x:?}");
        assert_eq!(state(&set("root"), X, y), BY_NPM, "{y:?}");
    }
    let registry = "registry=https://mirror.example/";
    assert_eq!(state(registry, ["1", &x], ["1", &y]), "read");
    // A package that is asked for by its address, though the registry has it.
    let by_address = [X[1], X[1]];
    assert_eq!(state("", by_address, Y), BY_NPM);
}

/// npm 12 does not read `npm-shrinkwrap.json`: `npm ci` fails without a
/// `package-lock.json`, or installs what that has.
#[test]
fn a_shrinkwrap_file_is_read_by_older_versions_of_npm_only() {
    let own = r#""dependencies":{"x":"1"}"#;
    let lock = |version: &str| {
        v3(&[
            &format!(r#""":{{{own}}}"#),
            &format!(r#""node_modules/x":{{"version":"{version}"}}"#),
        ])
    };
    let (shrinkwrap, another) = (lock("1.0.0"), lock("1.1.0"));
    let state = |more: &str, npmrc: &str, beside: Option<&str>| {
        let manifest = format!("{{{own}{more}}}");
        let mut files = vec![
            ("package.json", &manifest[..]),
            ("npm-shrinkwrap.json", &shrinkwrap),
            (".npmrc", npmrc),
        ];
        files.extend(beside.map(|text| ("package-lock.json", text)));
        let got = join_as_it_is(&files);
        assert_eq!(got.lockfile("package.json"), "npm-shrinkwrap.json");
        got.state("package.json")
    };
    assert_eq!(state("", "", None), BY_NPM);
    assert_eq!(state("", "", Some(&another)), BY_NPM);
    assert_eq!(state("", "", Some(&shrinkwrap)), "read");
    let dev = |version: &str| {
        format!(r#","devEngines":{{"packageManager":{{"name":"npm","version":"{version}"}}}}"#)
    };
    assert_eq!(state(&dev("<12"), "", None), "read");
    assert_eq!(state(&dev(">=11"), "", None), BY_NPM);
    assert_eq!(state(r#","packageManager":"npm@11.0.0""#, "", None), BY_NPM);
    let engines = r#","engines":{"npm":"<12"}"#;
    assert_eq!(state(engines, "", None), BY_NPM);
    assert_eq!(state(engines, "engine-strict=true", None), "read");
    // One that needs nothing has nothing to install.
    let empty = v3(&[r#""":{}"#]);
    let got = join_as_it_is(&[("package.json", "{}"), ("npm-shrinkwrap.json", &empty)]);
    assert_eq!(got.state("package.json"), "read");
}

/// What the older versions of npm fetch counts if npm 12 is left out. But npm
/// 11 has the settings too.
#[test]
fn a_project_that_leaves_out_npm_12_may_fetch_from_git() {
    let git = [
        "git+https://g.example/r.git",
        "git+https://g.example/r.git#01",
    ];
    let dev = r#","devEngines":{"packageManager":{"name":"npm","version":"^11"}}"#;
    assert_eq!(by_version("", "", git, Y), BY_NPM);
    assert_eq!(by_version(dev, "", git, Y), "read");
    assert_eq!(by_version(dev, "allow-git=none", git, Y), BY_NPM);
}

/// npm 12 refuses a lockfile of version 3 if `.npmrc` names a file with which
/// it changes packages, whether that is there or not.
#[test]
fn an_extension_file_in_an_npmrc_leaves_a_lockfile_in_doubt() {
    assert_eq!(by_version("", "extension-file=x.cjs", X, Y), NOT_COMPARED);
    assert_eq!(by_version("", "extension-file=", X, Y), NOT_COMPARED);
    assert_eq!(by_version("", "extension-file=null", X, Y), "read");
}

/// What a `.npmrc` sets counts also where it cannot be read: too large, a link,
/// or not UTF-8. npm 12.2.3 goes by it all the same.
#[test]
fn an_npmrc_that_was_not_read_is_not_absent() {
    let own = r#""dependencies":{"x":"1"}"#;
    let lock = v3(&[
        &format!(r#""":{{{own}}}"#),
        &format!(
            r#""node_modules/x":{{"version":"1.0.0","resolved":"{}"}}"#,
            X[1]
        ),
    ]);
    let manifest = format!("{{{own}}}");
    let of = |npmrc: Option<&[u8]>, unread: &[&str]| {
        let mut files = vec![
            ("package.json", manifest.as_bytes()),
            ("package-lock.json", lock.as_bytes()),
        ];
        files.extend(npmrc.map(|bytes| (".npmrc", bytes)));
        let files: Vec<SourceFile> = files
            .into_iter()
            .map(|(path, bytes)| SourceFile {
                path: path.into(),
                blob_oid: path.into(),
                kind: crate::parser::FileKind::Manifest,
                bytes: bytes.into(),
            })
            .collect();
        let unread: Vec<String> = unread.iter().map(|p| (*p).to_string()).collect();
        let out = crate::EcosystemParser::parse(
            &crate::js::JsParser,
            &crate::ParseInput {
                snapshot: &crate::SnapshotId {
                    repo_id: "acme/app".into(),
                    ref_name: "refs/heads/main".into(),
                    commit: "c1".into(),
                },
                files: &files,
                unread: &unread,
                gitlinks: &[],
                symlinks: &[],
                superproject_url: "https://example.test/x.git",
                limits: &Limits::DEFAULT,
            },
        );
        out.locks[0].modules[0].state
    };
    assert_eq!(of(None, &[]), StartsState::Read);
    assert_eq!(of(None, &["p/.npmrc"]), StartsState::Read);
    assert_eq!(of(None, &[".npmrc"]), super::NOT_COMPARED);
    assert_eq!(of(Some(b"# for npm\n"), &[]), StartsState::Read);
    assert_eq!(of(Some(b"# f\xfcr npm\n"), &[]), super::NOT_COMPARED);
    let marked = b"\xef\xbb\xbfextension-file=x.cjs\n";
    assert_eq!(of(Some(marked), &[]), super::NOT_COMPARED);
    assert_eq!(of(Some(b"\xef\xbb\xbf# for npm\n"), &[]), StartsState::Read);
}

/// What is there and not read of pnpm and Rush leaves an npm lockfile as it is, and
/// a `.npmrc` that is not read does not, whatever Rush says: npm reads that alone.
#[test]
fn the_files_of_other_tools_that_are_not_read_leave_a_lockfile_of_npm() {
    let own = r#""dependencies":{"x":"1"}"#;
    let of = |npmrc: Option<&str>, unread: &[&str]| {
        let lock = v3(&[
            &format!(r#""":{{{own}}}"#),
            r#""node_modules/x":{"version":"1.0.0","resolved":"https://registry.npmjs.org/x/-/x-1.0.0.tgz"}"#,
        ]);
        let manifest = format!(r#"{{"packageManager":"npm@10.9.0",{own}}}"#);
        let mut files = vec![
            ("a/package.json", &manifest[..]),
            ("a/package-lock.json", &lock),
        ];
        files.extend(npmrc.map(|text| ("a/.npmrc", text)));
        let files: Vec<SourceFile> = files
            .into_iter()
            .map(|(path, text)| SourceFile {
                path: path.into(),
                blob_oid: path.into(),
                kind: crate::parser::FileKind::Manifest,
                bytes: text.into(),
            })
            .collect();
        let unread: Vec<String> = unread.iter().map(|p| (*p).to_string()).collect();
        let out = crate::EcosystemParser::parse(
            &crate::js::JsParser,
            &crate::ParseInput {
                snapshot: &crate::SnapshotId {
                    repo_id: "acme/app".into(),
                    ref_name: "refs/heads/main".into(),
                    commit: "c1".into(),
                },
                files: &files,
                unread: &unread,
                gitlinks: &[],
                symlinks: &[],
                superproject_url: "https://example.test/x.git",
                limits: &Limits::DEFAULT,
            },
        );
        let hooks = out.diagnostics.iter();
        let hooks = hooks.filter(|d| d.message == crate::model::not_in_full::HOOKS);
        (out.locks[0].modules[0].state, hooks.count())
    };
    const RUSH: [&str; 2] = ["rush.json", "common/config/rush/.pnpmfile.cjs"];
    const HERE: [&str; 2] = ["a/.pnpmfile.cjs", "a/.pnpmfile.mjs"];
    let agrees = StartsState::Read;
    assert_eq!(of(None, &[]), (agrees, 0));
    assert_eq!(of(None, &HERE), (agrees, 0));
    assert_eq!(of(None, &RUSH), (agrees, 1));
    assert_eq!(of(None, &["a/.npmrc"]), (super::NOT_COMPARED, 0));
    let both = [RUSH[0], RUSH[1], "a/.npmrc"];
    assert_eq!(of(None, &both), (super::NOT_COMPARED, 1));
    // The settings of npm count as they do without those files.
    for (npmrc, state) in [
        ("dry-run=true", OMITTED_STATE),
        ("usage=${X?}", super::BY_VERSION),
        ("pnpmfile=x.cjs", agrees),
        ("cache=false", super::NOT_COMPARED),
    ] {
        assert_eq!(of(Some(npmrc), &[]), (state, 0), "{npmrc}");
        assert_eq!(of(Some(npmrc), &HERE), (state, 0), "{npmrc}");
        assert_eq!(of(Some(npmrc), &RUSH), (state, 1), "{npmrc}");
    }
}

const OMITTED_STATE: StartsState = super::OMITTED;

/// A long `devEngines` and a long `.npmrc` are gone through once, however many
/// members the workspace has.
#[test]
fn a_long_manifest_and_npmrc_take_linear_time() {
    let of = |n: usize| {
        let tools = vec![r#"{"name":"npm","version":"11"}"#; n].join(",");
        let own = r#""workspaces":["p/*"],"dependencies":{"x":"1"}"#;
        let root = format!(r#"{{{own},"devEngines":{{"packageManager":[{tools}]}}}}"#);
        let scope = |i| format!("@s{i}:registry=https://h{i}.example/npm/\n");
        let npmrc: String = (0..n).map(scope).collect();
        let mut packages = vec![
            format!(r#""":{{{own}}}"#),
            format!(
                r#""node_modules/x":{{"version":"1.0.0","resolved":"{}"}}"#,
                X[1]
            ),
        ];
        let mut files = vec![("package.json".to_string(), root)];
        for m in (0..n / 4).map(|i| format!("m{i}")) {
            let own = format!(r#""name":"{m}","version":"1.0.0""#);
            packages.push(format!(
                r#""node_modules/{m}":{{"resolved":"p/{m}","link":true}}"#
            ));
            packages.push(format!(r#""p/{m}":{{{own}}}"#));
            files.push((format!("p/{m}/package.json"), format!("{{{own}}}")));
        }
        let packages: Vec<&str> = packages.iter().map(String::as_str).collect();
        files.push(("package-lock.json".into(), v3(&packages)));
        files.push((".npmrc".into(), npmrc));
        let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (&p[..], &t[..])).collect();
        let once = || {
            let start = std::time::Instant::now();
            assert_eq!(join_as_it_is(&files).state("package.json"), "read");
            start.elapsed()
        };
        // The faster one, so that a pause of the machine does not count.
        once().min(once())
    };
    let (few, many) = (of(1000), of(8000));
    assert!(many < 24 * few, "{few:?} and {many:?}");
}

/// A link and a file that is too large are among those that were not read.
#[test]
fn an_npmrc_in_the_tree_that_is_not_given_is_noted() {
    let entry = |mode, path: &str| lanternfish_core::TreeEntry {
        mode,
        oid: "0".into(),
        size: Some(1),
        path: path.as_bytes().to_vec(),
    };
    let entries = [
        entry(lanternfish_core::EntryMode::Symlink, ".npmrc"),
        entry(lanternfish_core::EntryMode::Regular, "a/.npmrc"),
        entry(lanternfish_core::EntryMode::Regular, "b/.npmrc"),
    ];
    let group = crate::ParserGroup::Js;
    let found = crate::parser::unread_manifests(group, &entries, ["b/.npmrc"]);
    assert_eq!(found, [".npmrc", "a/.npmrc"]);
}

/// With `strict-allow-scripts` npm 11 and 12 refuse a package with an install
/// script that is not approved, and npm 10 installs it. What is approved is not
/// looked at. The scripts of the project itself need nobody's leave.
#[test]
fn an_install_script_counts_where_each_has_to_be_approved() {
    let of = |npmrc: &str, root: &str, x: &str| {
        let own = r#""dependencies":{"x":"1"}"#;
        let lock = v3(&[
            &format!(r#""":{{{own}{root}}}"#),
            &format!(
                r#""node_modules/x":{{"version":"1.0.0","resolved":"{}"{x}}}"#,
                X[1]
            ),
        ]);
        join_as_it_is(&[
            ("package.json", &format!("{{{own}}}")),
            ("package-lock.json", &lock),
            (".npmrc", npmrc),
        ])
        .state("package.json")
    };
    let mark = r#","hasInstallScript":true"#;
    let strict = "strict-allow-scripts=true";
    assert_eq!(of(strict, "", mark), BY_NPM);
    assert_eq!(of(strict, "", ""), "read");
    assert_eq!(of(strict, mark, ""), "read");
    assert_eq!(of(strict, "", r#","hasInstallScript":false"#), "read");
    // npm does not write this, and it can mean that there is one.
    assert_eq!(of(strict, "", r#","hasInstallScript":1"#), BY_NPM);
    assert_eq!(of("", "", mark), "read");
    assert_eq!(of("strict-npmrc=true", "", ""), BY_NPM);
}

/// npm 11 and 12 look into a folder that is asked for by its path, and the
/// lockfile does not say all that they find: `prepare` and a `binding.gyp` have
/// no mark in it. Each was tried with npm 10.9.11, 11.21.3 and 12.2.3.
#[test]
fn what_a_folder_runs_counts_where_each_has_to_be_approved() {
    let of = |npmrc: &str, is_member: bool, fields: &str, has_gyp: bool| {
        let own = match is_member {
            true => r#""workspaces":["f"],"dependencies":{"f":"file:f"}"#,
            false => r#""dependencies":{"f":"file:f"}"#,
        };
        let lock = v3(&[
            &format!(r#""":{{{own}}}"#),
            r#""node_modules/f":{"resolved":"f","link":true}"#,
            r#""f":{"name":"f","version":"1.0.0"}"#,
        ]);
        let gyp = if has_gyp { "f" } else { "g" };
        join_as_it_is(&[
            ("package.json", &format!("{{{own}}}")),
            ("package-lock.json", &lock),
            (".npmrc", npmrc),
            (
                "f/package.json",
                &format!(r#"{{"name":"f","version":"1.0.0"{fields}}}"#),
            ),
            (&format!("{gyp}/binding.gyp"), "{}"),
        ])
        .state("package.json")
    };
    let strict = "strict-allow-scripts=true";
    let script = |name: &str, text: &str| format!(r#","scripts":{{"{name}":"{text}"}}"#);
    for name in ["prepare", "preinstall", "install", "postinstall"] {
        let runs = script(name, "true");
        assert_eq!(of(strict, false, &runs, false), BY_NPM, "{name}");
        assert_eq!(of("", false, &runs, false), "read", "{name}");
        // It is the workspace's own.
        assert_eq!(of(strict, true, &runs, true), "read", "{name}");
        let empty = script(name, "");
        assert_eq!(of(strict, false, &empty, false), "read", "{name}");
    }
    let other = script("prepublish", "true");
    assert_eq!(of(strict, false, &other, false), "read");
    assert_eq!(of(strict, false, "", false), "read");
    assert_eq!(of(strict, false, "", true), BY_NPM);
    assert_eq!(of("", false, "", true), "read");
    assert_eq!(of(strict, false, r#","gypfile":false"#, true), "read");
    assert_eq!(of(strict, false, r#","gypfile":true"#, true), BY_NPM);
    // One that runs counts by itself, and npm builds beside one that is empty.
    for name in ["preinstall", "install"] {
        for (text, gypfile, state) in [
            ("true", "", BY_NPM),
            ("true", r#","gypfile":false"#, BY_NPM),
            ("", "", BY_NPM),
            ("", r#","gypfile":false"#, "read"),
        ] {
            let fields = script(name, text) + gypfile;
            assert_eq!(of(strict, false, &fields, true), state, "{fields}");
        }
    }
}

const OMITTED: &str = "partial omitted_by_settings";

/// The settings of the project that make npm install less than is listed. They
/// count if something is asked for in the way that is left out, by whomever.
#[test]
fn what_the_settings_leave_out_is_not_read() {
    let of = |npmrc: &str, section: &str, below: &str| {
        let own = format!(r#""{section}":{{"x":"1"}}"#);
        let lock = v3(&[
            &format!(r#""":{{{own}}}"#),
            &format!(
                r#""node_modules/x":{{"version":"1.0.0","resolved":"{}","{below}":{{"y":"1"}}}}"#,
                X[1]
            ),
            &format!(
                r#""node_modules/y":{{"version":"1.0.0","resolved":"{}"}}"#,
                Y[1]
            ),
        ]);
        join_as_it_is(&[
            ("package.json", &format!("{{{own}}}")),
            ("package-lock.json", &lock),
            (".npmrc", npmrc),
            // Only the one of the project counts.
            ("p/.npmrc", "omit=dev\nomit[]=optional\nomit[]=peer"),
        ])
        .state("package.json")
    };
    let (normal, dev) = ("dependencies", "devDependencies");
    let (optional, peer) = ("optionalDependencies", "peerDependencies");
    for (npmrc, section, below, state) in [
        ("", dev, optional, "read"),
        ("omit=dev", dev, normal, OMITTED),
        ("production=true", dev, normal, OMITTED),
        ("omit=dev\ninclude=dev", dev, normal, "read"),
        ("production=false", dev, normal, "read"),
        ("omit=dev", normal, optional, "read"),
        ("omit[]=optional", normal, optional, OMITTED),
        ("omit[]=optional", optional, normal, OMITTED),
        ("omit[]=optional", dev, normal, "read"),
        ("omit=peer", normal, peer, OMITTED),
        ("omit=peer", dev, optional, "read"),
        ("omit", normal, normal, OMITTED),
        // What npm 12 refuses goes first.
        ("omit=dev\nstrict-npmrc=true", dev, normal, BY_NPM),
    ] {
        assert_eq!(
            of(npmrc, section, below),
            state,
            "{npmrc:?} {section} {below}"
        );
    }
    // Version 1 does not say in which way something is asked for below the
    // project. It is never read, and a reason that comes first shows.
    let own = r#""dependencies":{"x":"1"}"#;
    let old = v1(&[&format!(
        r#""x":{{"version":"1.0.0","resolved":"{}"}}"#,
        X[1]
    )]);
    let of = |npmrc: &str| {
        join_as_it_is(&[
            ("package.json", &format!("{{{own}}}")),
            ("package-lock.json", &old),
            (".npmrc", npmrc),
        ])
        .state("package.json")
    };
    assert_eq!(of(""), "partial peers_not_recorded");
    assert_eq!(of("omit[]=optional"), OMITTED);
    // One that needs nothing has nothing to leave out.
    let empty = v3(&[r#""":{}"#]);
    let files = [
        ("package.json", "{}"),
        ("package-lock.json", &empty[..]),
        (".npmrc", "omit"),
    ];
    assert_eq!(join_as_it_is(&files).state("package.json"), "read");
}

/// These files with the packages as npm locks them: `x` needs the peer `p`, that
/// needs `pp`, and `z` needs `y`.
fn beside_an_npmrc(npmrc: &str, root: &str, packages: &[&str], more: &[(&str, &str)]) -> Joined {
    let package = |name: &&str| {
        let needs = match *name {
            "x" => r#","peerDependencies":{"p":"1"}"#,
            "p" => r#","dependencies":{"pp":"1"}"#,
            "z" => r#","dependencies":{"y":"1"}"#,
            _ => "",
        };
        format!(
            r#""node_modules/{name}":{{"version":"1.0.0","resolved":"https://registry.npmjs.org/{name}/-/{name}-1.0.0.tgz"{needs}}}"#
        )
    };
    let mut all = vec![format!(r#""":{{{root}}}"#)];
    all.extend(packages.iter().map(package));
    for (path, text) in more {
        if let Some(dir) = path.strip_suffix("/package.json") {
            let link = format!(r#""node_modules/{dir}":{{"resolved":"{dir}","link":true}}"#);
            all.extend([link, format!(r#""{dir}":{text}"#)]);
        }
    }
    let all: Vec<&str> = all.iter().map(String::as_str).collect();
    let (manifest, lock) = (format!("{{{root}}}"), v3(&all));
    let mut files = vec![
        ("package.json", &manifest[..]),
        ("package-lock.json", &lock),
        (".npmrc", npmrc),
    ];
    files.extend(more);
    join_as_it_is(&files)
}

/// With `legacy-peer-deps` npm 11 and 12 leave out what only peers lead to. npm
/// 10 does so only if the project has peers of its own. Each was tried with npm
/// 10.9.11, 11.21.3 and 12.2.3.
#[test]
fn what_only_peers_lead_to_is_not_read_if_npm_ignores_them() {
    const LEGACY: &str = "legacy-peer-deps=true";
    let of = |npmrc: &str, root: &str, packages: &[&str]| {
        beside_an_npmrc(npmrc, root, packages, &[]).state("package.json")
    };
    let x = r#""dependencies":{"x":"1"}"#;
    let q = r#""peerDependencies":{"q":"1"}"#;
    for (root, packages, state) in [
        (x, &["x", "p", "pp"][..], BY_NPM),
        (q, &["q"], OMITTED),
        (
            r#""dependencies":{"x":"1"},"peerDependencies":{"p":"1"}"#,
            &["x", "p", "pp"],
            OMITTED,
        ),
        // Something else leads there too.
        (
            r#""dependencies":{"x":"1","p":"1"}"#,
            &["x", "p", "pp"],
            "read",
        ),
        (
            r#""dependencies":{"z":"1"},"peerDependencies":{"y":"1"}"#,
            &["z", "y"],
            "read",
        ),
        (
            r#""devDependencies":{"q":"1"},"peerDependencies":{"q":"1"}"#,
            &["q"],
            "read",
        ),
        // It is not there with peers either.
        (
            r#""dependencies":{"y":"1"},"peerDependencies":{"q":"1"},"peerDependenciesMeta":{"q":{"optional":true}}"#,
            &["y"],
            "read",
        ),
        (r#""dependencies":{"z":"1"}"#, &["z", "y"], "read"),
    ] {
        assert_eq!(of("", root, packages), "read", "{root}");
        assert_eq!(of("legacy-peer-deps=false", root, packages), "read");
        assert_eq!(of(LEGACY, root, packages), state, "{root}");
    }
    // Every version leaves out what `omit` says.
    let both = format!("{LEGACY}\nomit=peer");
    assert_eq!(of(&both, x, &["x", "p", "pp"]), OMITTED);
    // One that is not there was left out by it before.
    assert_eq!(of(LEGACY, x, &["x"]), NO_PEER);

    // The peers of a member and of a folder count as those of any package.
    let a = r#"{"name":"a","version":"1.0.0","peerDependencies":{"q":"1"}}"#;
    for root in [
        r#""workspaces":["a"],"dependencies":{"y":"1"}"#,
        r#""dependencies":{"y":"1","a":"file:a"}"#,
    ] {
        let of = |npmrc| {
            let files = [("a/package.json", a)];
            beside_an_npmrc(npmrc, root, &["y", "q"], &files).state("package.json")
        };
        assert_eq!(of(""), "read", "{root}");
        assert_eq!(of(LEGACY), BY_NPM, "{root}");
    }

    // An optional peer is ignored as well, also for who does not reach it.
    let root = r#""workspaces":["a","b"]"#;
    let peer = r#""peerDependencies":{"q":"1"},"peerDependenciesMeta":{"q":{"optional":true}}"#;
    let files = [
        (
            "a/package.json",
            r#"{"name":"a","version":"1.0.0","dependencies":{"y":"1"}}"#,
        ),
        (
            "b/package.json",
            &format!(r#"{{"name":"b","version":"1.0.0",{peer}}}"#),
        ),
    ];
    for (npmrc, state) in [("", "read"), (LEGACY, BY_NPM)] {
        let got = beside_an_npmrc(npmrc, root, &["y", "q"], &files);
        assert_eq!(got.state("a/package.json"), state, "{npmrc}");
        assert_eq!(got.state("b/package.json"), NOT_COMPARED, "{npmrc}");
    }

    // Version 1 has the peers of the project alone.
    let old = v1(&[r#""q":{"version":"1.0.0"}"#]);
    let of = |npmrc: &str, root: &str| {
        join_as_it_is(&[
            ("package.json", root),
            ("package-lock.json", &old),
            (".npmrc", npmrc),
        ])
        .state("package.json")
    };
    let peer = r#"{"peerDependencies":{"q":"1"}}"#;
    assert_eq!(of("", peer), V1_AGREES);
    assert_eq!(of(LEGACY, peer), OMITTED);
    assert_eq!(of(LEGACY, r#"{"dependencies":{"q":"1"}}"#), V1_AGREES);
    let both = r#"{"dependencies":{"q":"1"},"peerDependencies":{"q":"1"}}"#;
    assert_eq!(of(LEGACY, both), V1_AGREES);
}

/// With `install-links` npm copies a folder that is asked for by its path, without
/// what it needs for its development. npm 11 and 12 keep the link, and install all,
/// if the path starts with `./` or `../` and stays in the project. Tried with npm
/// 10.9.11, 11.21.3 and 12.2.3, each on the lockfile of each.
#[test]
fn a_folder_that_is_copied_comes_without_what_is_for_its_development() {
    let of = |npmrc: &str, root: &str, section: &str| {
        let g = format!(r#"{{"name":"g","version":"1.0.0","{section}":{{"y":"1"}}}}"#);
        let files = [("g/package.json", &g[..])];
        beside_an_npmrc(npmrc, root, &["y"], &files).state("package.json")
    };
    let folder = r#""dependencies":{"g":"file:g"}"#;
    let near = r#""dependencies":{"g":"file:./g"}"#;
    let member = r#""workspaces":["g"],"dependencies":{"g":"1"}"#;
    let (dev, normal) = ("devDependencies", "dependencies");
    for (npmrc, root, section, state) in [
        ("", folder, dev, "read"),
        ("install-links=true", folder, dev, OMITTED),
        ("install-links=true", near, dev, BY_NPM),
        ("install-links=${X?}", folder, dev, BY_NPM),
        ("install-links=false", folder, dev, "read"),
        ("install-links=true", folder, normal, "read"),
        ("install-links=true", near, normal, "read"),
        ("install-links=true", member, dev, "read"),
    ] {
        assert_eq!(of(npmrc, root, section), state, "{npmrc} {root} {section}");
    }
    // Any other way to write the path is that of a copy.
    for path in ["./g", "file:g/", "file:x/../g", "file:/g"] {
        let root = format!(r#""dependencies":{{"g":"{path}"}}"#);
        assert_ne!(of("install-links=true", &root, dev), BY_NPM, "{path}");
    }
    let nearer = r#""dependencies":{"g":"file:././g"}"#;
    assert_eq!(of("install-links=true", nearer, dev), BY_NPM);
}

/// Who asks for a folder decides on the link: the project if it does, else the
/// members. The same runs of npm.
#[test]
fn the_project_goes_first_where_several_ask_for_a_folder() {
    let g = r#"{"name":"g","version":"1.0.0","devDependencies":{"y":"1"}}"#;
    let of = |of_root: &str, more: &[(&str, &str)]| {
        let mut files = vec![("g/package.json", g)];
        files.extend(more);
        // A project that declares nothing itself is read whatever holds.
        let got = beside_an_npmrc("install-links=true", of_root, &["y"], &files);
        got.state("a/package.json")
    };
    let asks = |name: &str| {
        format!(r#"{{"name":"{name}","version":"1.0.0","dependencies":{{"g":"file:../g"}}}}"#)
    };
    let (a, b) = (asks("a"), asks("b"));
    let members = r#""workspaces":["a","b"]"#;
    let both = [("a/package.json", &a[..]), ("b/package.json", &b)];
    assert_eq!(of(members, &both), BY_NPM);
    let too = |path: &str| format!(r#"{members},"dependencies":{{"g":"{path}"}}"#);
    assert_eq!(of(&too("file:g"), &both), OMITTED);
    assert_eq!(of(&too("file:./g"), &both), BY_NPM);
    // Without the project the members have to agree.
    let far = a.replace("file:../g", "../g");
    let mixed = [("a/package.json", &far[..]), ("b/package.json", &b)];
    assert_eq!(of(members, &mixed), BY_NPM);
    let far_too = b.replace("file:../g", "../g");
    let far = [("a/package.json", &far[..]), ("b/package.json", &far_too)];
    assert_eq!(of(members, &far), OMITTED);
}

/// A link to a folder outside the project is not kept, however its path is
/// written. Tried with npm 10.9.11, 11.21.3 and 12.2.3.
#[test]
fn a_folder_outside_the_project_is_copied_by_every_version() {
    let own = r#""dependencies":{"g":"file:../g","y":"1"}"#;
    let g = r#"{"name":"g","version":"1.0.0","devDependencies":{"y":"1"}}"#;
    let of = |npmrc: &str| {
        let lock = v3(&[
            &format!(r#""":{{{own}}}"#),
            &format!(r#""../g":{g}"#),
            r#""../node_modules/y":{"version":"1.0.0","resolved":"https://registry.npmjs.org/y/-/y-1.0.0.tgz"}"#,
            r#""node_modules/g":{"resolved":"../g","link":true}"#,
            r#""node_modules/y":{"version":"1.0.0","resolved":"https://registry.npmjs.org/y/-/y-1.0.0.tgz"}"#,
        ]);
        join_as_it_is(&[
            ("p/package.json", &format!("{{{own}}}")),
            ("p/package-lock.json", &lock),
            ("g/package.json", g),
            ("p/.npmrc", npmrc),
        ])
        .state("p/package.json")
    };
    assert_eq!(of("install-links=false"), "read");
    assert_eq!(of("install-links=true"), OMITTED);
}

/// The lockfile has in the folder itself what the project has in another version.
/// `npm ci` does not find that for a copy, and refuses the lockfile. Tried with npm
/// 10.9.11, 11.21.3 and 12.2.3, each on the lockfile of each.
#[test]
fn a_copy_of_a_folder_needs_a_version_of_its_own() {
    let of = |npmrc: &str, path: &str, section: &str, is_nested: bool| {
        let own = format!(r#""dependencies":{{"g":"{path}","ms":"2.0.0"}}"#);
        let wants = if is_nested { "^2.1.0" } else { "2.0.0" };
        let g = format!(r#"{{"name":"g","version":"1.0.0","{section}":{{"ms":"{wants}"}}}}"#);
        let ms = |at: &str, version: &str| {
            format!(
                r#""{at}node_modules/ms":{{"version":"{version}","resolved":"https://registry.npmjs.org/ms/-/ms-{version}.tgz"}}"#
            )
        };
        let mut packages = vec![
            format!(r#""":{{{own}}}"#),
            format!(r#""g":{g}"#),
            r#""node_modules/g":{"resolved":"g","link":true}"#.to_string(),
            ms("", "2.0.0"),
        ];
        packages.extend(is_nested.then(|| ms("g/", "2.1.3")));
        let packages: Vec<&str> = packages.iter().map(String::as_str).collect();
        join_as_it_is(&[
            ("package.json", &format!("{{{own}}}")),
            ("package-lock.json", &v3(&packages)),
            ("g/package.json", &g),
            (".npmrc", npmrc),
        ])
        .state("package.json")
    };
    let links = "install-links=true";
    let normal = "dependencies";
    for (npmrc, path, section, is_nested, state) in [
        ("", "file:./g", normal, true, "read"),
        (links, "file:./g", normal, true, BY_NPM),
        (links, "file:g", normal, true, NOT_COMPARED),
        (links, "file:g", "optionalDependencies", true, NOT_COMPARED),
        (links, "file:./g", normal, false, "read"),
        (links, "file:g", normal, false, "read"),
        // It is not installed at all.
        (links, "file:g", "devDependencies", true, OMITTED),
        (links, "file:./g", "devDependencies", true, BY_NPM),
        ("install-links=${X?}", "file:g", normal, true, BY_NPM),
    ] {
        let got = of(npmrc, path, section, is_nested);
        assert_eq!(got, state, "{npmrc} {path} {section} {is_nested}");
    }
}

/// The copy of a folder is beside what who asks for it has, and `npm ci` refuses a
/// peer that is there in another version. Tried with npm 10.9.11, 11.21.3 and
/// 12.2.3.
#[test]
fn a_copy_of_a_folder_can_clash_with_who_asks_for_it() {
    let of = |npmrc: &str, peer: &str, of_member: &str| {
        let own = r#""workspaces":["m"]"#;
        let m = format!(
            r#"{{"name":"m","version":"1.0.0","dependencies":{{"g":"file:../g","ms":"{of_member}"}}}}"#
        );
        let g =
            format!(r#"{{"name":"g","version":"1.0.0","peerDependencies":{{"{peer}":"2.1.3"}}}}"#);
        let package = |at: &str, name: &str, version: &str| {
            format!(
                r#""{at}node_modules/{name}":{{"version":"{version}","resolved":"https://registry.npmjs.org/{name}/-/{name}-{version}.tgz"}}"#
            )
        };
        let mut packages = vec![
            format!(r#""":{{{own}}}"#),
            format!(r#""m":{m}"#),
            format!(r#""g":{g}"#),
            r#""node_modules/m":{"resolved":"m","link":true}"#.to_string(),
            r#""node_modules/g":{"resolved":"g","link":true}"#.to_string(),
            package("", peer, "2.1.3"),
        ];
        packages.extend((of_member != "2.1.3").then(|| package("m/", "ms", of_member)));
        packages.extend((peer != "ms" && of_member == "2.1.3").then(|| package("", "ms", "2.1.3")));
        let packages: Vec<&str> = packages.iter().map(String::as_str).collect();
        join_as_it_is(&[
            ("package.json", &format!("{{{own}}}")),
            ("package-lock.json", &v3(&packages)),
            ("m/package.json", &m),
            ("g/package.json", &g),
            (".npmrc", npmrc),
        ])
        .state("m/package.json")
    };
    let links = "install-links=true";
    assert_eq!(of("", "ms", "2.0.0"), "read");
    assert_eq!(of(links, "ms", "2.0.0"), BY_NPM);
    assert_eq!(of(links, "ms", "2.1.3"), "read");
    assert_eq!(of(links, "other", "2.0.0"), "read");
}

/// Many members can ask for one folder with many peers. Not all pairs are looked
/// at, and the lockfile is not read then.
#[test]
fn the_pairs_of_who_asks_for_a_folder_and_its_peers_are_capped() {
    let of = |members: usize| {
        let names: Vec<String> = (0..300).map(|i| format!("p{i}")).collect();
        let peers: Vec<String> = names.iter().map(|n| format!(r#""{n}":"1""#)).collect();
        let g = format!(
            r#"{{"name":"g","version":"1.0.0","peerDependencies":{{{}}}}}"#,
            peers.join(",")
        );
        let member = |i| {
            format!(r#"{{"name":"m{i}","version":"1.0.0","dependencies":{{"g":"file:../g"}}}}"#)
        };
        let mut more = vec![("g/package.json".to_string(), g)];
        more.extend((0..members).map(|i| (format!("m{i}/package.json"), member(i))));
        let more: Vec<(&str, &str)> = more.iter().map(|(p, t)| (&p[..], &t[..])).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let root = r#""workspaces":["m*"]"#;
        beside_an_npmrc("install-links=true", root, &names, &more).state("m0/package.json")
    };
    assert_eq!(of(300), "read");
    assert_eq!(of(340), BY_NPM);
}

/// npm 10 looks for a folder that a copy asks for from where the copy is, and
/// fails if the project does not ask for it too.
#[test]
fn a_copy_that_asks_for_a_folder_is_not_read() {
    let of = |npmrc: &str, root: &str| {
        let g = r#"{"name":"g","version":"1.0.0","dependencies":{"h":"file:../h"}}"#;
        let h = r#"{"name":"h","version":"1.0.0","dependencies":{"y":"1"}}"#;
        let files = [("g/package.json", g), ("h/package.json", h)];
        beside_an_npmrc(npmrc, root, &["y"], &files).state("package.json")
    };
    for path in ["file:g", "file:./g"] {
        let root = format!(r#""dependencies":{{"g":"{path}"}}"#);
        assert_eq!(of("", &root), "read", "{path}");
        assert_eq!(of("install-links=true", &root), BY_NPM, "{path}");
        let root = format!(r#""dependencies":{{"g":"{path}","h":"file:h"}}"#);
        assert_eq!(of("install-links=true", &root), "read", "{path}");
    }
}

/// Where all versions of npm do the same, the reason is not that they differ. Tried
/// with npm 10.9.11, 11.21.3 and 12.2.3.
#[test]
fn what_every_version_leaves_out_does_not_depend_on_the_version() {
    // A copy is another tree than the one of the lockfile, so npm 10 finds out
    // again who is there for peers alone.
    let peer = |npmrc: &str, path: &str| {
        let g = r#"{"name":"g","version":"1.0.0","peerDependencies":{"y":"1"}}"#;
        let root = format!(r#""dependencies":{{"g":"{path}"}}"#);
        beside_an_npmrc(npmrc, &root, &["y"], &[("g/package.json", g)]).state("package.json")
    };
    let both = "legacy-peer-deps=true\ninstall-links=true";
    for path in ["file:g", "file:./g"] {
        assert_eq!(peer("legacy-peer-deps=true", path), BY_NPM, "{path}");
        assert_eq!(peer("install-links=true", path), "read", "{path}");
        assert_eq!(peer(both, path), OMITTED, "{path}");
    }
    let one = "legacy-peer-deps=${X?}\ninstall-links=true";
    assert_eq!(peer(one, "file:g"), BY_NPM);
    let one = "legacy-peer-deps=true\ninstall-links=${X?}";
    assert_eq!(peer(one, "file:g"), BY_NPM);

    // npm 12 does not fetch from there, and with some settings nobody does.
    let tar = "https://host.example/y.tgz";
    let own = format!(r#""dependencies":{{"y":"{tar}"}}"#);
    let of = |name: &str, npmrc: &str, mark: &str| {
        let y = format!(r#""node_modules/y":{{"version":"1.0.0","resolved":"{tar}"{mark}}}"#);
        join_as_it_is(&[
            ("package.json", &format!("{{{own}}}")),
            (name, &v3(&[&format!(r#""":{{{own}}}"#), &y])),
            (".npmrc", npmrc),
        ])
        .state("package.json")
    };
    let (lock, older) = ("package-lock.json", "npm-shrinkwrap.json");
    let script = r#","hasInstallScript":true"#;
    for (name, npmrc, mark, state) in [
        (lock, "", "", BY_NPM),
        (lock, "dry-run=true", "", OMITTED),
        (lock, "package-lock-only=true", "", OMITTED),
        (lock, "global=true", "", OMITTED),
        (lock, "usage=true", "", OMITTED),
        (lock, "dry-run=false", "", BY_NPM),
        (lock, "dry-run=${X?}", "", BY_NPM),
        (lock, "omit=optional", "", BY_NPM),
        // It looks at the settings and at the scripts first.
        (lock, "dry-run=true\nstrict-npmrc=true", "", BY_NPM),
        (lock, "usage=true\nstrict-npmrc=true", "", OMITTED),
        (
            lock,
            "dry-run=true\nstrict-allow-scripts=true",
            script,
            BY_NPM,
        ),
        (
            lock,
            "usage=true\nstrict-allow-scripts=true",
            script,
            OMITTED,
        ),
        (older, "dry-run=true", "", BY_NPM),
        (older, "usage=true", "", OMITTED),
        (older, "usage=${X?}", "", BY_NPM),
    ] {
        assert_eq!(of(name, npmrc, mark), state, "{name} {npmrc:?} {mark}");
    }
}

/// A setting that only npm 10 takes for given, and values that no version can use.
#[test]
fn a_value_that_npm_reads_in_another_way_is_not_read() {
    let of = |npmrc: &str| {
        let own = r#""dependencies":{"y":"1"}"#;
        beside_an_npmrc(npmrc, own, &["y"], &[]).state("package.json")
    };
    for (npmrc, state) in [
        ("usage=${X?}", BY_NPM),
        ("dry-run=${X?}", BY_NPM),
        ("usage=${X}", OMITTED),
        ("production=${X?}", "read"),
        ("usage=true\nproduction=${X?}", OMITTED),
        ("registry=${X?}", NOT_COMPARED),
        ("cache=false", NOT_COMPARED),
        ("prefix=null", NOT_COMPARED),
        ("registry=true", NOT_COMPARED),
        ("cafile=", NOT_COMPARED),
        ("cafile=${X?}", NOT_COMPARED),
        ("https-proxy=${X?}", NOT_COMPARED),
        ("before=x", NOT_COMPARED),
        ("loglevel=x", NOT_COMPARED),
        ("lockfile-version=9", NOT_COMPARED),
        (
            "before=2024-01-01\nloglevel=warn\nlockfile-version=2",
            "read",
        ),
        ("cache=x\nprefix=x", "read"),
        ("registry=https://registry.npmjs.org/", "read"),
    ] {
        assert_eq!(of(npmrc), state, "{npmrc}");
    }
    let own = r#""devDependencies":{"y":"1"}"#;
    for (npmrc, state) in [
        ("production=${X?}", BY_NPM),
        ("production=${X}", OMITTED),
        // Without the variable npm 10 installs nothing, and the others all but this.
        ("usage=${X?}\nproduction=true", BY_NPM),
        ("omit=dev\ndev=${X?}", BY_NPM),
    ] {
        let got = beside_an_npmrc(npmrc, own, &["y"], &[]);
        assert_eq!(got.state("package.json"), state, "{npmrc}");
    }
}

/// Settings with which npm installs nothing, or only for a part of a workspace.
#[test]
fn an_installation_of_nothing_or_of_a_part_is_not_read() {
    let z = r#""dependencies":{"z":"1"}"#;
    let alone = |npmrc| beside_an_npmrc(npmrc, z, &["z", "y"], &[]).state("package.json");
    let root = r#""workspaces":["a"],"dependencies":{"z":"1"}"#;
    let a = r#"{"name":"a","version":"1.0.0","dependencies":{"q":"1"}}"#;
    let shared = |npmrc| {
        let files = [("a/package.json", a)];
        let got = beside_an_npmrc(npmrc, root, &["z", "y", "q"], &files);
        assert_eq!(got.state("a/package.json"), got.state("package.json"));
        got.state("package.json")
    };
    for (npmrc, by_itself, with_members) in [
        ("", "read", "read"),
        ("dry-run=true", OMITTED, OMITTED),
        ("package-lock-only=true", OMITTED, OMITTED),
        ("global=true", OMITTED, OMITTED),
        ("location=global", OMITTED, OMITTED),
        ("usage=true", OMITTED, OMITTED),
        ("workspaces=true", OMITTED, OMITTED),
        ("workspaces=false", "read", OMITTED),
        ("workspace=a", OMITTED, OMITTED),
        (
            "workspaces=true\ninclude-workspace-root=true",
            OMITTED,
            "read",
        ),
    ] {
        assert_eq!(alone(npmrc), by_itself, "{npmrc}");
        assert_eq!(shared(npmrc), with_members, "{npmrc}");
    }
}

/// What is left out goes by the section that npm goes by if a name is in several,
/// and by what the lockfile has. Tried with npm 10.9.11, 11.21.3 and 12.2.3.
#[test]
fn what_the_project_declares_is_left_out_by_its_kind() {
    let (dev, optional) = ("omit=dev", "omit=optional");
    let both = |a: &str, b: &str| format!(r#""{a}":{{"y":"1"}},"{b}":{{"y":"1"}}"#);
    let one = |a: &str| format!(r#""{a}":{{"y":"1"}}"#);
    let (normal, for_dev) = ("dependencies", "devDependencies");
    for (npmrc, root, state) in [
        (dev, one(for_dev), OMITTED),
        (dev, one(normal), "read"),
        (dev, one("optionalDependencies"), "read"),
        (dev, one("peerDependencies"), "read"),
        (optional, one("optionalDependencies"), OMITTED),
        (optional, one(for_dev), "read"),
        ("omit=peer", one("peerDependencies"), OMITTED),
        ("omit=peer", one(normal), "read"),
        (dev, both(normal, for_dev), OMITTED),
        (optional, both(normal, for_dev), "read"),
        (dev, both("optionalDependencies", for_dev), OMITTED),
        (dev, both("peerDependencies", for_dev), OMITTED),
    ] {
        let got = beside_an_npmrc(npmrc, &root, &["y"], &[]);
        assert_eq!(got.state("package.json"), state, "{npmrc} {root}");
    }
    // An optional peer that is not there is not left out.
    let root = r#""dependencies":{"y":"1"},"peerDependencies":{"q":"1"},"peerDependenciesMeta":{"q":{"optional":true}}"#;
    let got = beside_an_npmrc("omit=peer", root, &["y"], &[]);
    assert_eq!(got.state("package.json"), "read");
}

/// npm refuses a lockfile with a gap whatever it leaves out, so that is what a
/// module says that does not reach the gap.
#[test]
fn what_is_left_out_does_not_hide_that_npm_refuses_the_lockfile() {
    let root = r#""workspaces":["a"],"devDependencies":{"q":"1"}"#;
    let a = r#"{"name":"a","version":"1.0.0","dependencies":{"z":"1"}}"#;
    let of = |npmrc: &str, packages: &[&str]| {
        let got = beside_an_npmrc(npmrc, root, packages, &[("a/package.json", a)]);
        [got.state("package.json"), got.state("a/package.json")]
    };
    for (npmrc, state) in [
        ("", "read"),
        ("omit=dev", OMITTED),
        ("dry-run=true", OMITTED),
    ] {
        assert_eq!(of(npmrc, &["q", "z", "y"]), [state, state], "{npmrc}");
        let gap = of(npmrc, &["q", "z"]);
        assert_eq!(gap, [NOT_COMPARED, MISSING], "{npmrc}");
    }
}

/// `:443` in an address is the same as nothing. Tried with npm 12.2.3.
#[test]
fn the_port_of_the_scheme_need_not_be_written() {
    let at = |host: &str, name: &str| format!("https://{host}/{name}/-/{name}-1.0.0.tgz");
    let state = |npmrc: &str, host: &str| {
        let (x, y) = (at(host, "x"), at(host, "y"));
        by_version("", npmrc, ["1", &x], ["1", &y])
    };
    let mirror = "registry=https://mirror.example:443/";
    assert_eq!(state(mirror, "mirror.example"), "read");
    assert_eq!(state(mirror, "mirror.example:443"), "read");
    assert_eq!(state(mirror, "mirror.example:8443"), BY_NPM);
    let plain = "registry=https://mirror.example/";
    assert_eq!(state(plain, "mirror.example:443"), "read");
}

/// Whether npm fetches a package goes by all who ask for it, by whether one of
/// them is the project or a member, and by the name of its folder.
#[test]
fn what_is_fetched_goes_by_who_asks_for_it() {
    let own = |needs: &str| format!(r#""dependencies":{{{needs}}}"#);
    let of = |npmrc: &str, root: &str, packages: &[&str], files: &[(&str, &str)]| {
        let first = format!(r#""":{{{}}}"#, own(root));
        let mut all = vec![&first[..]];
        all.extend(packages);
        let (manifest, lock) = (format!("{{{}}}", own(root)), v3(&all));
        let mut given = vec![
            ("package.json", &manifest[..]),
            ("package-lock.json", &lock),
            (".npmrc", npmrc),
        ];
        given.extend(files);
        join_as_it_is(&given).state("package.json")
    };
    // One asks by a range and the other by the address of the same package.
    let y = format!(
        r#""node_modules/y":{{"version":"1.0.0","resolved":"{}"}}"#,
        Y[1]
    );
    let x = |y: &str| {
        format!(
            r#""node_modules/x":{{"version":"1.0.0","resolved":"{}","dependencies":{{"y":"{y}"}}}}"#,
            X[1]
        )
    };
    let needs = r#""x":"1","y":"1""#;
    assert_eq!(of("", needs, &[&x("1"), &y], &[]), "read");
    assert_eq!(of("", needs, &[&x(Y[1]), &y], &[]), BY_NPM);

    // `root` is for the project and its members, and not for another folder.
    let url = "https://h.example/z.tgz";
    let z = format!(r#""node_modules/z":{{"version":"1.0.0","resolved":"{url}"}}"#);
    let f = own(&format!(r#""z":"{url}""#));
    let folder = [
        r#""node_modules/f":{"resolved":"f","link":true}"#.to_string(),
        format!(r#""f":{{"name":"f","version":"1.0.0",{f}}}"#),
        z,
    ];
    let folder: Vec<&str> = folder.iter().map(String::as_str).collect();
    let manifest = format!(r#"{{"name":"f","version":"1.0.0",{f}}}"#);
    let files = [("f/package.json", &manifest[..])];
    let state = |npmrc: &str| of(npmrc, r#""f":"file:f""#, &folder, &files);
    assert_eq!(state("allow-remote=all"), "read");
    assert_eq!(state("allow-remote=root"), BY_NPM);

    // The scope of an alias is that of its own name.
    let alias = |name: &str| {
        let needs = format!(r#""{name}":"npm:@s/a@1""#);
        let a = format!(
            r#""node_modules/{name}":{{"name":"@s/a","version":"1.0.0","resolved":"https://registry.npmjs.org/@s/a/-/a-1.0.0.tgz"}}"#
        );
        of("@s:registry=https://o.example/", &needs, &[&a], &[])
    };
    assert_eq!(alias("b"), "read");
    assert_eq!(alias("@s/b"), BY_NPM);
}

/// That a package is missing comes before that npm 12 does not fetch another
/// one: no version of npm takes the lockfile then.
#[test]
fn a_lockfile_with_a_gap_does_not_go_by_the_version_of_npm() {
    let lock = |more: &str| {
        v3(&[
            r#""":{"workspaces":["p/*"]}"#,
            r#""node_modules/m":{"resolved":"p/m","link":true}"#,
            r#""node_modules/n":{"resolved":"p/n","link":true}"#,
            r#""p/m":{"name":"m","version":"1.0.0","dependencies":{"x":"1"}}"#,
            r#""p/n":{"name":"n","version":"1.0.0","dependencies":{"y":"1"}}"#,
            r#""node_modules/x":{"version":"1.0.0","resolved":"https://mirror.example/x/-/x-1.0.0.tgz"}"#,
            &format!(
                r#""node_modules/y":{{"version":"1.0.0","resolved":"{}"{more}}}"#,
                Y[1]
            ),
        ])
    };
    let of = |more: &str| {
        let member = |name: &str, needs: &str| {
            format!(r#"{{"name":"{name}","version":"1.0.0","dependencies":{{"{needs}":"1"}}}}"#)
        };
        join_as_it_is(&[
            ("package.json", r#"{"workspaces":["p/*"]}"#),
            ("package-lock.json", &lock(more)),
            ("p/m/package.json", &member("m", "x")),
            ("p/n/package.json", &member("n", "y")),
        ])
        .state("p/m/package.json")
    };
    assert_eq!(of(""), BY_NPM);
    assert_eq!(of(r#","dependencies":{"gone":"1"}"#), NOT_COMPARED);
}

/// What came along is in the archive of another package, so a name that nobody
/// asks for was changed by hand and says nothing of what is installed.
#[test]
fn a_package_that_came_along_under_another_name_is_not_confirmed() {
    let of = |marks: [&str; 2], spec: &str, name: &str| {
        let own = r#"{"dependencies":{"a":"1"}}"#;
        let [list, mark] = marks;
        let lock = v3(&[
            &format!(r#""":{own}"#),
            &format!(
                r#""node_modules/a":{{"version":"1.0.0"{list},"dependencies":{{"x":"{spec}"}}}}"#
            ),
            &format!(r#""node_modules/a/node_modules/x":{{{name}"version":"1.0.0"{mark}}}"#),
        ]);
        pair(own, &lock).state("package.json")
    };
    let (list, mark) = (r#","bundleDependencies":["x"]"#, r#","inBundle":true"#);
    let y = r#""name":"y","#;
    for marks in [[list, mark], [list, ""], ["", mark]] {
        assert_eq!(of(marks, "1", ""), "read", "{marks:?}");
        assert_eq!(of(marks, "1", r#""name":"x","#), "read", "{marks:?}");
        assert_eq!(of(marks, "npm:y@1", y), "read", "{marks:?}");
        assert_eq!(of(marks, "1", y), NOT_CONFIRMED, "{marks:?}");
    }
    // npm fetches any other package by the name that is stated.
    assert_eq!(of(["", ""], "1", y), "read");
}

// ------------------------------------------------------ limits of ranges

/// `^0.2` does not take 0.3, and `^0` not 1.0.
#[test]
fn a_caret_before_a_zero_ends_at_the_next_number() {
    for (spec, inside, outside) in [
        ("^0.2.3", ["0.2.3", "0.2.99"], ["0.2.2", "0.3.0"]),
        ("^0.2", ["0.2.0", "0.2.99"], ["0.1.9", "0.3.0"]),
        ("^0.2.x", ["0.2.0", "0.2.99"], ["0.1.9", "0.99.0"]),
        ("^0.0", ["0.0.0", "0.0.9"], ["0.1.0", "1.0.0"]),
        ("^0.0.3", ["0.0.3", "0.0.3"], ["0.0.2", "0.0.4"]),
        ("^0.x", ["0.0.0", "0.99.0"], ["1.0.0", "1.0.0-0"]),
        ("^0", ["0.0.0", "0.99.0"], ["1.0.0", "1.0.0-0"]),
        (
            "^0.2.3-rc.1",
            ["0.2.3-rc.2", "0.2.4"],
            ["0.2.4-rc.2", "0.3.0"],
        ),
    ] {
        let mut ranges = Ranges::new(Ecosystem::Npm, 100, &LockCaps::DEFAULT);
        for (versions, want) in [(inside, true), (outside, false)] {
            for version in versions {
                let got = ranges.satisfied(spec, version);
                assert_eq!(got, Some(want), "{spec} and {version}");
            }
        }
    }
    let state = |range: &str| {
        let own = format!(r#"{{"dependencies":{{"react":"{range}"}}}}"#);
        let react = r#""node_modules/react":{"version":"0.3.0"}"#;
        let lock = r#""":{"dependencies":{"react":"*"}}"#;
        pair(&own, &v3(&[lock, react])).state("package.json")
    };
    assert_eq!(state("^0.3.0"), "read");
    assert_eq!(state("^0.2.0"), STALE);
}

/// A longer text or number npm can refuse or count in another way.
#[test]
fn a_text_or_a_number_that_is_too_long_is_not_understood() {
    let text = |len: usize| format!(">=1{}", " >=1".repeat(100))[..len].to_string();
    // It is cut after a whole word.
    let (longest, longer) = (text(247) + "  1", text(247) + "   1");
    assert_eq!([longest.len(), longer.len()], [250, 251]);
    let version = |len: usize| format!("1.0.0-{}", "a".repeat(len - 6));
    let number = |digits: usize| "9".repeat(digits);
    let of = |range: &str, version: &str| {
        let (range, version) = (range.to_string(), version.to_string());
        let mut ranges = Ranges::new(Ecosystem::Npm, 100, &LockCaps::DEFAULT);
        ranges.satisfied(&range, &version)
    };
    assert_eq!(of(&longest, "1.0.0"), Some(true));
    assert_eq!(of(&longer, "1.0.0"), None);
    assert_eq!(
        of(&format!(">={}", version(200)), &version(250)),
        Some(true)
    );
    assert_eq!(of(&format!(">={}", version(200)), &version(251)), None);
    assert_eq!(of("*", &format!("{}.0.0", number(15))), Some(true));
    assert_eq!(of("*", &format!("{}.0.0", number(16))), None);
    assert_eq!(of(&format!("<{}", number(15)), "1.0.0"), Some(true));
    assert_eq!(of(&format!("<{}", number(16)), "1.0.0"), None);
}
