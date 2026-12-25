//! Tests of the join of `Cargo.toml` files and `Cargo.lock`: one per rule.

use super::*;
use crate::facts::locks::tests::{Joined, join};

const STALE: &str = "partial stale_lockfile";
const NO_ENTRY: &str = "not_read stale_lockfile";
const NOT_COMPARED: &str = "partial declaration_not_compared";
/// All that can be compared agrees, and there is a crate from elsewhere.
const AGREES: &str = "partial features_not_recorded";
const MISSING: &str = "partial package_missing";

/// Whether nothing was found to differ or to be in doubt.
fn agrees(state: &str) -> bool {
    matches!(state, "read" | AGREES)
}

const INDEX: &str = "registry+https://github.com/rust-lang/crates.io-index";

/// `name version source`, and what it depends on.
type Package<'p> = (&'p str, &'p [&'p str]);

/// A version 4 file with these packages.
fn lock(packages: &[Package<'_>]) -> String {
    format!("version = 4\n{}", unversioned(packages))
}

fn unversioned(packages: &[Package<'_>]) -> String {
    let mut out = String::new();
    for (id, deps) in packages {
        let mut id = id.splitn(3, ' ');
        out += &format!(
            "\n[[package]]\nname = \"{}\"\nversion = \"{}\"\n",
            id.next().unwrap(),
            id.next().unwrap()
        );
        if let Some(source) = id.next() {
            out += &format!("source = \"{source}\"\n");
        }
        if !deps.is_empty() {
            out += &format!("dependencies = {deps:?}\n");
        }
    }
    out
}

/// A lone package `app` with this text after its `[package]` table.
fn app(rest: &str) -> String {
    format!("[package]\nname = \"app\"\nversion = \"0.1.0\"\n{rest}\n")
}

fn pair(manifest: &str, lock: &str) -> Joined {
    join(&[("Cargo.toml", manifest), ("Cargo.lock", lock)])
}

/// The state of `app` with these dependencies, when the lockfile lists the
/// packages of `locked` under it.
fn state(dependencies: &str, locked: &[&str]) -> String {
    let names: Vec<String> = locked
        .iter()
        .map(|p| p.splitn(3, ' ').take(2).collect::<Vec<_>>().join(" "))
        .collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut packages: Vec<Package<'_>> = vec![("app 0.1.0", &names)];
    packages.extend(locked.iter().map(|p| (*p, &[][..])));
    with_a(
        &app(&format!("[dependencies]\n{dependencies}")),
        &lock(&packages),
    )
}

/// The state of `app` with this manifest, beside a package `a` 1.2.0 in the
/// folder of that name.
fn with_a(manifest: &str, lock: &str) -> String {
    let a = "[package]\nname = \"a\"\nversion = \"1.2.0\"\n";
    let files = [
        ("Cargo.toml", manifest),
        ("Cargo.lock", lock),
        ("a/Cargo.toml", a),
    ];
    join(&files).state("Cargo.toml")
}

fn registry(package: &str) -> String {
    format!("{package} {INDEX}")
}

#[test]
fn a_healthy_workspace_is_read_and_starts_at_its_own_entries() {
    let a = registry("a 1.2.0");
    let build = registry("build_tool 0.3.1");
    let got = join(&[
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\n[workspace.package]\n\
             version = \"0.1.0\"\n[workspace.dependencies]\n\
             a = \"1\"\nlib = { path = \"crates/lib\", version = \"0.1\" }\n",
        ),
        (
            "crates/app/Cargo.toml",
            "[package]\nname = \"app\"\nversion.workspace = true\n[dependencies]\n\
             a.workspace = true\nlib.workspace = true\n\
             [target.'cfg(unix)'.build-dependencies]\nbuild_tool = \"0.3\"\n",
        ),
        (
            "crates/lib/Cargo.toml",
            "[package]\nname = \"lib\"\nversion = \"0.1.0\"\n[dev-dependencies]\n\
             a = \"1.1\"\nlib = { path = \".\", features = [\"x\"] }\n",
        ),
        (
            "Cargo.lock",
            &lock(&[
                (&a, &[]),
                ("app 0.1.0", &["a", "build_tool", "lib"]),
                (&build, &[]),
                ("lib 0.1.0", &["a"]),
            ]),
        ),
    ]);
    for (manifest, starts) in [
        ("Cargo.toml", vec![]),
        ("crates/app/Cargo.toml", vec!["app@0.1.0 Own".to_string()]),
        ("crates/lib/Cargo.toml", vec!["lib@0.1.0 Own".to_string()]),
    ] {
        assert_eq!(got.lockfile(manifest), "Cargo.lock");
        // The root has no dependencies of its own.
        let state = if starts.is_empty() { "read" } else { AGREES };
        assert_eq!(got.state(manifest), state, "{manifest}");
        assert_eq!(got.starts(manifest), starts);
    }
    assert_eq!(got.0.locks.len(), 1);
}

#[test]
fn a_module_without_an_entry_is_not_read() {
    let a = registry("a 1.2.0");
    let entry = (&a[..], &[][..]);
    let manifest = app("[dependencies]\na = \"1\"");
    let without = lock(&[entry, ("other 0.1.0", &["a"])]);
    let got = pair(&manifest, &without);
    assert_eq!(got.state("Cargo.toml"), NO_ENTRY);
    assert!(got.starts("Cargo.toml").is_empty());
    // A package of a registry with the same name is not the module.
    let published = lock(&[entry, (&registry("app 0.1.0"), &["a"])]);
    assert_eq!(pair(&manifest, &published).state("Cargo.toml"), NO_ENTRY);
    // One that declares nothing needs nothing.
    assert_eq!(pair(&app(""), &without).state("Cargo.toml"), "read");
    // Only its own version has moved: the entry is still the one of the
    // module, and Cargo refuses it with `--locked`.
    let moved = lock(&[entry, ("app 0.0.9", &["a"])]);
    let got = pair(&manifest, &moved);
    assert_eq!(got.state("Cargo.toml"), STALE);
    assert_eq!(got.starts("Cargo.toml"), ["app@0.0.9 Own"]);
}

/// Below a workspace: a root manifest with this text, and packages, each
/// with its folder, name and what follows its `[package]` table. The
/// lockfile has `member`, which needs `a`.
fn workspace(root: &str, packages: &[(&str, &str, &str)]) -> Joined {
    let a = registry("a 1.2.0");
    let mut files = vec![
        ("Cargo.toml".to_string(), root.to_string()),
        (
            "Cargo.lock".to_string(),
            lock(&[(&a, &[]), ("member 0.1.0", &["a"])]),
        ),
    ];
    for (dir, name, rest) in packages {
        files.push((
            format!("{dir}/Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n{rest}\n"),
        ));
    }
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    join(&files)
}

const NEEDS_A: &str = "[dependencies]\na = \"1\"";

#[test]
fn a_package_that_is_no_member_has_no_lockfile() {
    // It has the name and the dependency of a member.
    let got = workspace(
        "[workspace]\nmembers = [\"m\"]\n",
        &[("m", "member", NEEDS_A), ("examples/t", "member", NEEDS_A)],
    );
    assert_eq!(got.state("m/Cargo.toml"), AGREES);
    assert_eq!(got.starts("m/Cargo.toml"), ["member@0.1.0 Own"]);
    assert_eq!(got.lockfile("examples/t/Cargo.toml"), "none");
    assert_eq!(got.state("Cargo.toml"), "read");
}

#[test]
fn members_are_found_as_cargo_finds_them() {
    let is_member = |root: &str, dir: &str, others: &[(&str, &str, &str)]| {
        let mut packages = vec![(dir, "x", "")];
        packages.extend_from_slice(others);
        workspace(root, &packages).lockfile(&format!("{dir}/Cargo.toml")) == "Cargo.lock"
    };
    let ws = |fields: &str| format!("[workspace]\n{fields}\n");
    for (fields, dir, want) in [
        ("members = [\"c/*\"]", "c/x", true),
        ("members = [\"./c/x/\"]", "c/x", true),
        ("members = [\"c/?\"]", "c/x", true),
        ("members = [\"**/x\"]", "c/d/x", true),
        ("members = [\"c/*\"]", "c/d/x", false),
        ("members = [\"c/*\"]", "d/x", false),
        ("", "c/x", false),
        ("members = [\"c/*\"]\nexclude = [\"c/x\"]", "c/x", false),
        ("members = [\"c/x\"]\nexclude = [\"c\"]", "c/x", true),
        // We do not know whether these name it.
        ("members = [\"c/[a-z]\"]", "c/x", true),
        ("members = [\"c/[a-z]*\"]", "c/x", true),
        ("members = [\"gone\"]", "c/x", true),
        ("members = [7]", "c/x", true),
        ("members = \"c/x\"", "c/x", true),
    ] {
        assert_eq!(is_member(&ws(fields), dir, &[]), want, "{fields}, {dir}");
    }

    // A path dependency of a member is one, and so on.
    let on_x = "x = { path = \"../x\" }";
    let members = ws("members = [\"m\"]");
    for section in [
        "dependencies",
        "dev-dependencies",
        "build-dependencies",
        "target.'cfg(unix)'.dependencies",
    ] {
        let m = format!("[{section}]\ny = {{ path = \"../y\" }}");
        let y = format!("[{section}]\n{on_x}");
        assert!(is_member(&members, "x", &[("m", "m", &m), ("y", "y", &y)]));
        // Not if only another package that is no member asks for it.
        assert!(!is_member(&members, "x", &[("m", "m", ""), ("y", "y", &y)]));
    }
    // An inherited path starts at the workspace, and counts once it is used.
    let inherited = format!("{members}[workspace.dependencies]\nx = {{ path = \"x\" }}");
    let uses = "[dependencies]\nx.workspace = true";
    assert!(is_member(&inherited, "x", &[("m", "m", uses)]));
    assert!(!is_member(&inherited, "x", &[("m", "m", "")]));
    // So a folder of that name beside the member's manifest is not meant.
    let beside = [("m", "m", uses), ("m/x", "other", "")];
    assert!(is_member(&inherited, "x", &beside));
    let beside = [("m", "m", uses), ("x", "other", "")];
    assert!(!is_member(&inherited, "m/x", &beside));
    // The root package is a member, so what it asks for is one too.
    let root = app("[workspace]\n[dependencies]\nx = { path = \"x\" }");
    assert!(is_member(&root, "x", &[]));
    // A path dependency that is not there may have led to it, unless it is
    // outside the workspace or left out of it.
    let gone = "[dependencies]\ngone = { path = \"../gone\" }";
    assert!(is_member(&members, "x", &[("m", "m", gone)]));
    let excluded = ws("members = [\"m\"]\nexclude = [\"gone\"]");
    assert!(!is_member(&excluded, "x", &[("m", "m", gone)]));
    let outside = "[dependencies]\ngone = { path = \"../../gone\" }";
    assert!(!is_member(&members, "x", &[("m", "m", outside)]));
    // So may a member that was not read in full.
    let cut = "[dependencies]\na = 7";
    assert!(is_member(&members, "x", &[("m", "m", cut)]));
    let cut = format!("{members}[target]\ny = 7");
    assert!(is_member(&cut, "x", &[("m", "m", "")]));
}

/// `exclude` does not count for what lies below an exact member, only for
/// what lies below a glob.
#[test]
fn a_package_below_an_exact_member_is_not_excluded() {
    for (members, lockfile) in [("m", "Cargo.lock"), ("m*", "none"), ("other", "none")] {
        let got = join(&[
            (
                "Cargo.toml",
                &format!("[workspace]\nmembers = [\"{members}\", \"n\"]\nexclude = [\"m\"]\n"),
            ),
            (
                "n/Cargo.toml",
                "[package]\nname = \"n\"\nversion = \"0.1.0\"\n\
                 [dependencies]\nx = { path = \"../m/in\" }\n",
            ),
            (
                "m/Cargo.toml",
                "[package]\nname = \"m\"\nversion = \"0.1.0\"\n",
            ),
            (
                "m/in/Cargo.toml",
                "[package]\nname = \"x\"\nversion = \"0.1.0\"\n",
            ),
            (
                "Cargo.lock",
                &lock(&[("m 0.1.0", &[]), ("n 0.1.0", &["x"]), ("x 0.1.0", &[])]),
            ),
        ]);
        assert_eq!(got.lockfile("m/in/Cargo.toml"), lockfile, "{members}");
    }
}

/// The lockfile of `vendor/x`, which has one of its own, and that of the
/// root, whose package needs `vendor/x`. The root manifest has these lists.
fn vendored(members: &str, exclude: &str) -> [String; 2] {
    let manifest = format!(
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\
         [dependencies]\nx = {{ path = \"vendor/x\" }}\n\
         [workspace]\nmembers = {members}\nexclude = {exclude}\n"
    );
    let mut text = lock(&[("app 0.1.0", &["x"]), ("x 0.1.0", &[])]);
    if members.contains("\"m\"") {
        text += &unversioned(&[("m 0.1.0", &[])]);
    }
    let package = |name: &str| format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n");
    let got = join(&[
        ("Cargo.toml", &manifest),
        ("Cargo.lock", &text),
        ("m/Cargo.toml", &package("m")),
        ("vendor/x/Cargo.toml", &package("x")),
        ("vendor/x/Cargo.lock", &text),
    ]);
    ["vendor/x/Cargo.toml", "Cargo.toml"].map(|m| match got.state(m).as_str() {
        "none" => "none".to_string(),
        "read" => got.lockfile(m).to_string(),
        state => state.to_string(),
    })
}

/// Cargo takes an entry of `members` or `exclude` for the start of a path,
/// and compares it part by part as it is written. The expected values are
/// those of `cargo metadata`.
#[test]
fn members_and_exclude_are_compared_as_cargo_compares_them() {
    const ROOT: &str = "Cargo.lock";
    const OWN: &str = "vendor/x/Cargo.lock";
    for (members, exclude, x, root) in [
        (r#"["m"]"#, r#"["vendor"]"#, OWN, ROOT),
        // The root is the start of every path in it.
        (r#"[".", "m"]"#, r#"["vendor"]"#, ROOT, ROOT),
        (r#"["", "m"]"#, r#"["vendor"]"#, ROOT, ROOT),
        (r#"["./"]"#, r#"["vendor/x"]"#, ROOT, ROOT),
        (r#"["."]"#, r#"["."]"#, ROOT, ROOT),
        // The root stays in its workspace, but what it asks for does not.
        (r#"["m"]"#, r#"["."]"#, OWN, ROOT),
        (r#"["m"]"#, r#"[""]"#, OWN, ROOT),
        (r#"["m"]"#, r#"["/"]"#, OWN, ROOT),
        (r#"["m"]"#, r#"["Cargo.toml"]"#, "none", ROOT),
        // `..` is a part like any other.
        (r#"["m"]"#, r#"["m/../vendor"]"#, ROOT, ROOT),
        (r#"["m/../vendor/x"]"#, r#"["vendor"]"#, OWN, ROOT),
        (r#"["vendor/x"]"#, r#"["vendor"]"#, ROOT, ROOT),
        // So is a blank, and the manifest at the end.
        (r#"["m"]"#, r#"[" vendor"]"#, ROOT, ROOT),
        (r#"["m"]"#, r#"["vendor//x/."]"#, OWN, ROOT),
        (r#"["m"]"#, r#"["vendor/x/Cargo.toml"]"#, OWN, ROOT),
        (r#"["vendor/x/Cargo.toml"]"#, r#"["vendor"]"#, ROOT, ROOT),
        (r#"["m"]"#, r#"["/vendor"]"#, ROOT, ROOT),
        // That separates folders on one system and not on another.
        (r#"["m"]"#, r#"['vendor\x']"#, NOT_COMPARED, ROOT),
    ] {
        let want = [x, root].map(str::to_string);
        assert_eq!(vendored(members, exclude), want, "{members}, {exclude}");
    }
}

/// The state of `Cargo.toml` files under the lockfile that lists each, or
/// `none`.
fn listed(files: &[(&str, &str)], manifests: &[&str]) -> Vec<String> {
    let got = join(files);
    let of = |m: &&str| format!("{} {}", got.lockfile(m), got.state(m));
    manifests.iter().map(of).collect()
}

/// A backslash separates folders on one system and not on another. Where the
/// two lead to different workspaces, the package is listed under a lockfile
/// that can be in force, and said not to be compared.
#[test]
fn a_package_is_listed_where_a_backslash_makes_its_workspace_uncertain() {
    let x = "[package]\nname = \"x\"\nversion = \"0.1.0\"\n";
    let text = lock(&[("app 0.1.0", &["x"]), ("x 0.1.0", &[])]);
    let root = |lists: &str| {
        app(&format!(
            "[dependencies]\nx = {{ path = \"vendor/x\" }}\n[workspace]\n{lists}"
        ))
    };
    let not_compared = format!("Cargo.lock {NOT_COMPARED}");
    for (lists, x_is) in [
        (r"exclude = ['vendor\x']", &not_compared[..]),
        (r"exclude = ['.\']", &not_compared),
        (r"exclude = ['vendor', 'other\x']", &not_compared),
        // On one system it keeps the package from being left out.
        (
            "exclude = ['vendor']\nmembers = ['vendor\\x']",
            &not_compared,
        ),
        ("members = ['.', 'vendor\\x']", "Cargo.lock read"),
        ("exclude = ['vendor']", "none none"),
    ] {
        let files = [
            ("Cargo.toml", &root(lists)[..]),
            ("Cargo.lock", &text),
            ("vendor/x/Cargo.toml", x),
        ];
        let got = listed(&files, &["Cargo.toml", "vendor/x/Cargo.toml"]);
        assert_eq!(got, ["Cargo.lock read", x_is], "{lists}");
    }

    // The nearest one that can be in force and has a lockfile.
    let ws = r"exclude = ['x\']";
    let inner = format!("[workspace]\n{ws}\n");
    let two = |inner_lock: bool, outer: &str| {
        let mut files = vec![
            ("Cargo.toml", outer),
            ("Cargo.lock", &text[..]),
            ("in/Cargo.toml", &inner),
            ("in/x/Cargo.toml", x),
        ];
        files.extend(inner_lock.then_some(("in/Cargo.lock", &text[..])));
        listed(&files, &["in/x/Cargo.toml"]).remove(0)
    };
    // What one workspace leaves uncertain, the next one does not settle.
    let members = "[workspace]\nmembers = [\"in/x\"]\n";
    assert_eq!(two(true, members), format!("Cargo.lock {NOT_COMPARED}"));
    let leaves_out = "[workspace]\nexclude = [\"in\"]\n";
    assert_eq!(
        two(true, leaves_out),
        format!("in/Cargo.lock {NOT_COMPARED}")
    );
    assert_eq!(two(false, leaves_out), "none none");
}

/// The same for what a package says itself, and for a workspace that leaves
/// out its own root on one system only.
#[test]
fn a_backslash_can_make_a_named_or_an_own_workspace_uncertain() {
    let text = lock(&[("x 0.1.0", &[])]);
    let x = "[package]\nname = \"x\"\nversion = \"0.1.0\"\n";
    let to_ws = format!("{x}workspace = \"..\"\n");
    let not_compared = format!("Cargo.lock {NOT_COMPARED}");
    for (exclude, want) in [(r"x\", &not_compared[..]), ("x", "none none")] {
        let root = format!("[workspace]\nmembers = [\"other\"]\nexclude = ['{exclude}']\n");
        let files = [
            ("Cargo.toml", &root[..]),
            ("Cargo.lock", &text),
            ("x/Cargo.toml", &to_ws),
            ("other/Cargo.toml", "[package]\nname = \"o\"\n"),
        ];
        assert_eq!(listed(&files, &["x/Cargo.toml"]), [want], "{exclude}");
    }

    for (lists, own_lock, state) in [
        (r"exclude = ['.\']", true, NOT_COMPARED),
        (r"exclude = ['.\']", false, NOT_COMPARED),
        ("exclude = ['.']\nmembers = ['.\\']", true, NOT_COMPARED),
        // On every system.
        (r"exclude = ['Cargo.toml', 'y\']", true, "read"),
    ] {
        let own = format!("{x}[workspace]\n{lists}\n");
        let mut files = vec![
            ("Cargo.toml", "[workspace]\nmembers = [\"in\"]\n"),
            ("Cargo.lock", &text[..]),
            ("in/Cargo.toml", &own),
        ];
        files.extend(own_lock.then_some(("in/Cargo.lock", &text[..])));
        let got = listed(&files, &["in/Cargo.toml"]).remove(0);
        assert_eq!(got, format!("Cargo.lock {state}"), "{lists}, {own_lock}");
        // Without another workspace above it is the root all the same.
        if own_lock {
            let got = listed(&files[2..], &["in/Cargo.toml"]);
            assert_eq!(got, ["in/Cargo.lock read"], "{lists}");
        }
    }
}

/// Cargo can read a manifest that we cannot. If it is above a package, or
/// where the package says that its workspace is, it can be its workspace. So
/// a lockfile below it, and one beside it, can both be in force or not.
#[test]
fn below_a_manifest_that_was_not_read_nothing_is_compared() {
    let [in_agrees, m_agrees] = ["in", "m"].map(|dir| format!("{dir}/Cargo.lock {AGREES}"));
    let member = "[package]\nname = \"member\"\nversion = \"0.1.0\"\n[dependencies]\na = \"1\"\n";
    let named = member.replace("[dep", "workspace = \"../ws\"\n[dep");
    let a = registry("a 1.2.0");
    let text = lock(&[(&a, &[]), ("member 0.1.0", &["a"])]);
    let deep = format!(
        "[workspace]\nmembers = [\"m\"]\n[workspace.metadata]\nx = {}1{}\n",
        "[".repeat(70),
        "]".repeat(70)
    );
    let ws = "[workspace]\nmembers = [\"m\", \"in/m\"]\n";
    let own = format!("m/Cargo.lock {NOT_COMPARED}");
    let above = format!("Cargo.lock {NOT_COMPARED}");
    type Files<'f> = &'f [(&'f str, &'f str)];
    let cases: [(Files<'_>, &str, &str); 9] = [
        (&[("m/Cargo.lock", &text)], "m", &m_agrees),
        (&[("Cargo.toml", &deep), ("m/Cargo.lock", &text)], "m", &own),
        (
            &[("Cargo.toml", "[package\n"), ("m/Cargo.lock", &text)],
            "m",
            &own,
        ),
        // It has no lockfile of its own.
        (&[("Cargo.toml", &deep), ("Cargo.lock", &text)], "m", &above),
        (&[("Cargo.toml", &deep)], "m", "none none"),
        // Between a package and the workspace above.
        (
            &[
                ("Cargo.toml", ws),
                ("Cargo.lock", &text),
                ("in/Cargo.toml", &deep),
            ],
            "in/m",
            &above,
        ),
        // Above the workspace, where Cargo does not look.
        (
            &[
                ("Cargo.toml", &deep),
                ("in/Cargo.toml", "[workspace]\nmembers = [\"m\"]\n"),
                ("in/Cargo.lock", &text),
            ],
            "in/m",
            &in_agrees,
        ),
        // Beside it: that says nothing.
        (
            &[("n/Cargo.toml", &deep), ("m/Cargo.lock", &text)],
            "m",
            &m_agrees,
        ),
        // What another package is said to be in.
        (
            &[("ws/Cargo.toml", &deep), ("ws/Cargo.lock", &text)],
            "named",
            "ws/Cargo.lock partial declaration_not_compared",
        ),
    ];
    for (files, dir, want) in cases {
        let manifest = format!("{dir}/Cargo.toml");
        let mut files = files.to_vec();
        files.push((&manifest, if dir == "named" { &named } else { member }));
        assert_eq!(listed(&files, &[&manifest]), [want], "{files:?}");
    }
}

/// It can have a lockfile of its own, and the workspace none.
#[test]
fn a_package_whose_workspace_is_uncertain_is_listed_under_its_own_lockfile() {
    let text = lock(&[("x 0.1.0", &[])]);
    let x = "[package]\nname = \"x\"\nversion = \"0.1.0\"\n";
    // On one system it is a member, and on the other it is left out.
    let root = "[workspace]\nmembers = ['v\\x\\']\nexclude = [\"v\"]\n";
    let files = [
        ("Cargo.toml", root),
        ("v/x/Cargo.toml", x),
        ("v/x/Cargo.lock", &text),
    ];
    let own = format!("v/x/Cargo.lock {NOT_COMPARED}");
    assert_eq!(listed(&files, &["v/x/Cargo.toml"]), [own]);
}

/// Also of a package that declares nothing, beside a lockfile that cannot be
/// read, it is said that this may not be the one in force.
#[test]
fn a_package_in_doubt_is_not_read_without_a_lockfile_that_is() {
    let x = "[package]\nname = \"x\"\n";
    for (text, want) in [
        ("version = 4\n", "not_read"),
        (&lock(&[("x 0.0.0", &[])]), ""),
    ] {
        let files = [
            ("Cargo.toml", "[package\n"),
            ("Cargo.lock", text),
            ("x/Cargo.toml", x),
            (
                "y/Cargo.toml",
                "[package]\nname = \"y\"\n[dependencies]\na = \"1\"\n",
            ),
        ];
        let got = join(&files);
        assert_eq!(got.state("x/Cargo.toml"), NOT_COMPARED);
        let y = if want.is_empty() { NOT_COMPARED } else { want };
        assert_eq!(got.state("y/Cargo.toml"), y);
    }
}

/// Where `x` is listed when the workspace in `r` has the member `p`, which
/// leads to `y`, and `y` leads to `x`. `x` has a lockfile of its own. `y` is
/// in this folder, with this text after its `[package]` table.
fn through(y_dir: &str, y_manifest: &str) -> String {
    let text = lock(&[("p 0.1.0", &["y"]), ("x 0.1.0", &[]), ("y 0.1.0", &["x"])]);
    let package = |name: &str, to: &str| {
        let to = match to {
            "" => String::new(),
            _ => format!("[dependencies]\n{to}\n"),
        };
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n{to}")
    };
    let up = "../".repeat(y_dir.split('/').count());
    let y = y_manifest.replace("TO_X", &format!("x = {{ path = \"{up}r/x\" }}"));
    let got = join(&[
        ("r/Cargo.toml", "[workspace]\nmembers = [\"p\"]\n"),
        ("r/Cargo.lock", &text),
        (
            "r/p/Cargo.toml",
            &package("p", &format!("y = {{ path = \"../../{y_dir}\" }}")),
        ),
        (&format!("{y_dir}/Cargo.toml"), &y),
        ("r/in/Cargo.toml", "[workspace]\nmembers = [\"y\"]\n"),
        ("r/x/Cargo.toml", &package("x", "")),
    ]);
    got.lockfile("r/x/Cargo.toml").to_string()
}

/// Cargo goes on from a member through a package below the root, whatever
/// workspace that one finds for itself, but through none beside the root and
/// through no other root.
#[test]
fn a_member_leads_through_packages_below_the_root() {
    let y = "[package]\nname = \"y\"\nversion = \"0.1.0\"\n[dependencies]\nTO_X\n";
    let is_root = format!("{y}[workspace]\n");
    assert_eq!(through("r/y", y), "r/Cargo.lock");
    assert_eq!(through("r/in/y", y), "r/Cargo.lock");
    assert_eq!(through("out/y", y), "none");
    // Its name starts like that of the root.
    assert_eq!(through("r-y", y), "none");
    assert_eq!(through("r/y", &is_root), "none");
    // One that is no package can hide where it leads.
    assert_eq!(through("r/in/y", "[profile.dev]\n"), "r/Cargo.lock");
}

/// Of `<dir>/Cargo.toml` in `members` Cargo makes nothing, if the folder has
/// a package. If it has none, we do not know what was meant.
#[test]
fn a_manifest_among_the_members_is_skipped() {
    for (members, x) in [
        ("\"m\"", "none"),
        ("\"m\", \"m/Cargo.toml\"", "none"),
        ("\"m\", \"in/y/Cargo.toml\"", "none"),
        ("\"m\", \"gone/Cargo.toml\"", "Cargo.lock"),
        ("\"m\", \"m/Cargo.lock\"", "Cargo.lock"),
    ] {
        let root = format!("[workspace]\nmembers = [{members}]\n");
        let text = lock(&[("m 0.1.0", &[]), ("x 0.1.0", &[])]);
        let got = join(&[
            ("Cargo.toml", &root),
            ("Cargo.lock", &text),
            ("m/Cargo.toml", "[package]\nname = \"m\"\n"),
            ("in/Cargo.toml", "[workspace]\nmembers = [\"y\"]\n"),
            ("in/y/Cargo.toml", "[package]\nname = \"y\"\n"),
            ("x/Cargo.toml", "[package]\nname = \"x\"\n"),
        ]);
        assert_eq!(got.lockfile("x/Cargo.toml"), x, "{members}");
    }
}

/// What a package says of its workspace comes before what lies above it. It
/// has to be a workspace.
#[test]
fn a_package_is_in_the_workspace_that_it_names() {
    let text = lock(&[("p 0.1.0", &[])]);
    let of = |to: &str| {
        let p = format!("[package]\nname = \"p\"\nversion = \"0.1.0\"\nworkspace = \"{to}\"\n");
        let got = join(&[
            ("Cargo.toml", "[workspace]\nmembers = [\"in/p\"]\n"),
            ("Cargo.lock", &text),
            ("ws/Cargo.toml", "[workspace]\nmembers = [\"../in/p\"]\n"),
            ("ws/Cargo.lock", &text),
            ("lone/Cargo.toml", "[package]\nname = \"lone\"\n"),
            ("lone/Cargo.lock", &text),
            ("in/p/Cargo.toml", &p),
        ]);
        got.lockfile("in/p/Cargo.toml").to_string()
    };
    assert_eq!(of("../../ws"), "ws/Cargo.lock");
    assert_eq!(of("../.."), "Cargo.lock");
    assert_eq!(of("../../lone"), "none");
    assert_eq!(of("../../gone"), "none");
}

/// A package that names a workspace which leaves it out is no member, and
/// what it leads to is none by that.
#[test]
fn a_member_that_is_left_out_leads_nowhere() {
    let text = lock(&[("p 0.1.0", &["x"]), ("x 0.1.0", &[])]);
    let of = |exclude: &str| {
        let root = format!("[workspace]\nmembers = [\"o\", \"p*\"]\nexclude = [\"{exclude}\"]\n");
        let p = "[package]\nname = \"p\"\nversion = \"0.1.0\"\nworkspace = \"..\"\n\
                 [dependencies]\nx = { path = \"../x\" }\n";
        let got = join(&[
            ("Cargo.toml", &root),
            ("Cargo.lock", &text),
            ("o/Cargo.toml", "[package]\nname = \"o\"\n"),
            ("p/Cargo.toml", p),
            ("x/Cargo.toml", "[package]\nname = \"x\"\n"),
        ]);
        ["p/Cargo.toml", "x/Cargo.toml"].map(|m| got.lockfile(m).to_string())
    };
    assert_eq!(of("other"), ["Cargo.lock", "Cargo.lock"]);
    assert_eq!(of("p"), ["none", "none"]);
}

/// `exclude` of a folder below an exact member has no effect either.
#[test]
fn a_folder_below_an_exact_member_cannot_be_excluded() {
    for (members, want) in [
        ("[\"vendor\"]", "Cargo.lock"),
        ("[\"m\"]", "vendor/x/Cargo.lock"),
    ] {
        // `vendor` needs a manifest to be a member.
        let got = join(&[
            (
                "Cargo.toml",
                &format!("[workspace]\nmembers = {members}\nexclude = [\"vendor/x\"]\n"),
            ),
            ("m/Cargo.toml", "[package]\nname = \"m\"\n"),
            (
                "vendor/Cargo.toml",
                "[package]\nname = \"v\"\n[dependencies]\nx = { path = \"x\" }\n",
            ),
            ("vendor/x/Cargo.toml", "[package]\nname = \"x\"\n"),
            ("vendor/x/Cargo.lock", &lock(&[("x 0.0.0", &[])])),
            ("Cargo.lock", &lock(&[("x 0.0.0", &[])])),
        ]);
        assert_eq!(got.lockfile("vendor/x/Cargo.toml"), want, "{members}");
    }
}

/// A package that one workspace excludes can be in the next one above, and
/// one below a package goes where that package says it belongs.
#[test]
fn the_search_for_a_workspace_goes_on_above() {
    let package = |name: &str, rest: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n{rest}")
    };
    let text = lock(&[("p 0.1.0", &["x"]), ("x 0.1.0", &[])]);
    let got = join(&[
        ("Cargo.toml", "[workspace]\nmembers = [\"in/x\"]\n"),
        ("Cargo.lock", &text),
        ("in/Cargo.toml", "[workspace]\nexclude = [\"x\"]\n"),
        ("in/x/Cargo.toml", &package("x", "")),
        ("in/x/Cargo.lock", &text),
    ]);
    assert_eq!(got.lockfile("in/x/Cargo.toml"), "Cargo.lock");

    // So is a workspace that excludes itself.
    for (exclude, lockfile) in [("x", "in/Cargo.lock"), (".", "Cargo.lock")] {
        let own = format!("[workspace]\nexclude = [\"{exclude}\"]\n");
        let got = join(&[
            ("Cargo.toml", "[workspace]\nmembers = [\"in\"]\n"),
            ("Cargo.lock", &text),
            ("in/Cargo.toml", &package("x", &own)),
            ("in/Cargo.lock", &text),
        ]);
        assert_eq!(got.lockfile("in/Cargo.toml"), lockfile, "{exclude}");
    }

    // `y` is in another workspace, and still leads to `x`.
    let got = join(&[
        ("Cargo.toml", "[workspace]\nmembers = [\"p\"]\n"),
        ("Cargo.lock", &text),
        (
            "p/Cargo.toml",
            &package("p", "[dependencies]\ny = { path = \"../in/y\" }\n"),
        ),
        ("in/Cargo.toml", "[workspace]\nmembers = [\"y\"]\n"),
        (
            "in/y/Cargo.toml",
            &package("y", "[dependencies]\nx = { path = \"../../x\" }\n"),
        ),
        ("x/Cargo.toml", &package("x", "")),
        ("x/Cargo.lock", &text),
    ]);
    assert_eq!(got.lockfile("x/Cargo.toml"), "Cargo.lock");

    let below = |to: &str| {
        let needs_x = "[dependencies]\nx = { path = \"x\" }\n";
        let got = join(&[
            ("ws/Cargo.toml", "[workspace]\nmembers = [\"../p\"]\n"),
            ("ws/Cargo.lock", &text),
            (
                "p/Cargo.toml",
                &package("p", &format!("workspace = \"{to}\"\n{needs_x}")),
            ),
            ("p/x/Cargo.toml", &package("x", "")),
            ("p/x/Cargo.lock", &text),
            ("p/Cargo.lock", &text),
        ]);
        ["p/Cargo.toml", "p/x/Cargo.toml"].map(|m| got.lockfile(m).to_string())
    };
    assert_eq!(below("../ws"), ["ws/Cargo.lock", "ws/Cargo.lock"]);
    // Cargo refuses both if there is no workspace.
    assert_eq!(below("../gone"), ["none", "none"]);
    assert_eq!(below("../../gone"), ["none", "none"]);
}

/// Workspaces in each other, all of which leave out what lies in them: each
/// is compared once with each one above it, however long the paths and the
/// lists are.
#[test]
fn workspaces_in_each_other_take_one_step_each() {
    let of = |n: usize, folder: &str, exclude: &str| {
        let text = format!("[workspace]\nexclude = [{exclude}]\n");
        let files: Vec<(String, String)> = (0..n)
            .map(|i| (folder.repeat(i) + "Cargo.toml", text.clone()))
            .collect();
        steps(&files)
    };
    assert_eq!(of(100, "a/", "\".\""), 100 * 99 / 2);
    assert_eq!(of(100, "a/b/c/", "\".\""), 100 * 99 / 2);
    let many = "\"a/b\", \"a/b/c/a\", \"x\", \"y\", \".\"";
    assert_eq!(of(100, "a/b/c/", many), 100 * 99 / 2);
}

/// The steps of joining these files.
fn steps(files: &[(String, String)]) -> usize {
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (&p[..], &t[..])).collect();
    crate::globs::STEPS.set(0);
    join(&files);
    crate::globs::STEPS.get()
}

/// A path that many declarations inherit is followed once.
#[test]
fn an_inherited_path_is_followed_once() {
    let of = |declarations: usize, section: &str, levels: usize| {
        let path = ["b"; 2000][..levels].join("/");
        let uses: String = (0..declarations)
            .map(|i| format!("[target.t{i}.{section}]\nx.workspace = true\n"))
            .collect();
        let root = app(&format!(
            "[workspace]\nexclude = [\"b\"]\n[workspace.dependencies]\n\
             x = {{ path = \"{path}\" }}\n{uses}"
        ));
        steps(&[
            ("Cargo.toml".into(), root),
            ("Cargo.lock".into(), lock(&[("app 0.1.0", &[])])),
        ])
    };
    let one = of(1, "dependencies", 1500);
    let long = 3000 / 16;
    assert!(one > 2 * long, "{one}");
    // The others take a few steps each, however long the path is.
    for section in ["dependencies", "dev-dependencies"] {
        let more = of(400, section, 1500) - of(1, section, 1500);
        assert!(more < 399 * 30, "{section}: {more}");
        assert_eq!(more, of(400, section, 10) - of(1, section, 10));
    }
}

/// A package that many workspaces lead to is gone through once, and each
/// workspace then follows what it leads to, not each declaration.
#[test]
fn a_package_is_gone_through_once_for_all_workspaces() {
    let of = |workspaces: usize, declarations: usize| {
        let mut files = Vec::new();
        for i in 0..workspaces {
            let to_p = "a/".repeat(workspaces - i) + "p";
            let root = format!("[workspace]\nmembers = [\"{to_p}\"]\n");
            files.push(("a/".repeat(i) + "Cargo.toml", root));
            files.push(("a/".repeat(i) + "Cargo.lock", lock(&[("p 0.1.0", &[])])));
        }
        let deep = "a/".repeat(workspaces);
        let to_q: String = (0..declarations)
            .map(|i| format!("d{i} = {{ path = \"../q\" }}\n"))
            .collect();
        let package = |name: &str| format!("[package]\nname = \"{name}\"\n[dependencies]\n");
        files.push((format!("{deep}p/Cargo.toml"), package("p") + &to_q));
        files.push((format!("{deep}q/Cargo.toml"), package("q")));
        steps(&files)
    };
    // Every declaration is read once, whoever asks.
    let each = of(1, 101) - of(1, 100);
    assert_eq!(of(1, 400) - of(1, 100), 300 * each);
    let each = of(20, 101) - of(20, 100);
    // Each of the lockfiles has to hold it.
    assert!(each <= 20 * 27, "{each}");
    assert_eq!(of(20, 400) - of(20, 100), 300 * each);
}

/// With too many globs in `members`, or one that is too long, we do not know
/// who the members are.
#[test]
fn the_globs_of_members_are_capped() {
    let lockfile = |globs: &[String]| {
        let root = format!("[workspace]\nmembers = {globs:?}\n");
        let got = workspace(&root, &[("x", "member", NEEDS_A)]);
        got.lockfile("x/Cargo.toml").to_string()
    };
    let many = |n: usize| (0..n).map(|i| format!("c{i}/*")).collect::<Vec<_>>();
    assert_eq!(lockfile(&many(256)), "none");
    assert_eq!(lockfile(&many(257)), "Cargo.lock");
    let long = |n: usize| [format!("{}*", "c".repeat(n - 1))];
    assert_eq!(lockfile(&long(256)), "none");
    assert_eq!(lockfile(&long(257)), "Cargo.lock");
}

/// Past a cap on the globs, or on the steps of the search, it is said that
/// the packages are not compared. The root is a member all the same.
#[test]
fn a_search_for_members_that_takes_too_long_is_said() {
    use crate::globs::{MAX_STEPS, STEPS};
    let states = |globs: &[String], dir: &str, others: usize| {
        let root = app(&format!("[workspace]\nmembers = {globs:?}\n"));
        let others: Vec<String> = (0..others).map(|i| format!("{dir}{i}")).collect();
        let mut packages = vec![(dir, "member", NEEDS_A)];
        packages.extend(others.iter().map(|d| (d.as_str(), "other", "")));
        STEPS.set(0);
        let got = workspace(&root, &packages);
        let member = got.state(&format!("{dir}/Cargo.toml"));
        (member, got.state("Cargo.toml"), STEPS.get())
    };
    let many = |n: usize| (0..n).map(|i| format!("c{i}/*")).collect::<Vec<_>>();
    let not_compared = |s: (String, String, usize)| (s.0 == NOT_COMPARED, s.1 == "read");
    assert_eq!(states(&many(256), "x", 0).0, "none");
    assert_eq!(not_compared(states(&many(257), "x", 0)), (true, true));

    let (glob, dir) = ("**/".to_string() + &"a/".repeat(30), "a/".repeat(60) + "p");
    let deep = |n: usize| (0..n).map(|i| format!("{glob}z{i}")).collect::<Vec<_>>();
    let few = states(&deep(4), &dir, 9);
    assert_eq!(few.0, "none");
    assert!(few.2 < 4 * 10 * 4000, "{}", few.2);
    let all = states(&deep(256), &dir, 100);
    assert!(all.2 < MAX_STEPS + 1000, "{}", all.2);
    assert_eq!(not_compared(all), (true, true));
}

/// A glob counts however many folders it has.
#[test]
fn a_glob_with_many_levels_names_members() {
    let root = format!("[workspace]\nmembers = [\"{}*\"]\n", "*/".repeat(99));
    let dir = ["a"; 100].join("/");
    let got = workspace(&root, &[(&dir, "member", NEEDS_A)]);
    assert_eq!(got.state(&format!("{dir}/Cargo.toml")), AGREES);
}

#[test]
fn a_workspace_in_a_folder_has_its_own_members() {
    let package = |name: &str, rest: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n{rest}\n")
    };
    let lock = lock(&[("x 0.1.0", &[]), ("y 0.1.0", &[])]);
    // `z` is beside the workspace, so asking for it says nothing of it.
    let y = package("y", "[dependencies]\nz = { path = \"../../z\" }");
    let got = join(&[
        ("ws/Cargo.toml", "[workspace]\nmembers = [\"c/*\"]\n"),
        ("ws/Cargo.lock", &lock),
        ("ws/c/x/Cargo.toml", &package("x", "")),
        ("ws/y/Cargo.toml", &y),
        ("z/Cargo.toml", &package("z", "")),
        ("c/x/Cargo.toml", &package("x", "")),
    ]);
    for (manifest, lockfile) in [
        ("ws/Cargo.toml", "ws/Cargo.lock"),
        ("ws/c/x/Cargo.toml", "ws/Cargo.lock"),
        ("ws/y/Cargo.toml", "none"),
        ("z/Cargo.toml", "none"),
        ("c/x/Cargo.toml", "none"),
    ] {
        assert_eq!(got.lockfile(manifest), lockfile, "{manifest}");
    }
}

#[test]
fn a_member_that_could_not_be_read_may_lead_to_others() {
    let root = "[workspace]\nmembers = [\"c/*\"]\n";
    for (broken, lockfile) in [("c/y/Cargo.toml", "Cargo.lock"), ("d/y/Cargo.toml", "none")] {
        let got = join(&[
            ("Cargo.toml", root),
            ("Cargo.lock", "version = 4\n"),
            ("x/Cargo.toml", &app("")),
            (broken, "[package\n"),
        ]);
        assert_eq!(got.lockfile("x/Cargo.toml"), lockfile, "{broken}");
    }
}

#[test]
fn a_name_that_two_packages_have_leads_to_no_entry() {
    // Whether the second is a member cannot be told.
    let got = workspace(
        "[workspace]\nmembers = [\"m\", \"examples/[a-z]\"]\n",
        &[("m", "member", NEEDS_A), ("examples/t", "member", NEEDS_A)],
    );
    for manifest in ["m/Cargo.toml", "examples/t/Cargo.toml"] {
        assert_eq!(got.state(manifest), NO_ENTRY, "{manifest}");
        assert!(got.starts(manifest).is_empty());
    }
}

#[test]
fn a_new_declaration_is_stale() {
    let a = registry("a 1.2.0");
    assert_eq!(state("a = \"1\"", &[&a]), AGREES);
    assert_eq!(state("a = \"1\"\nb = \"1\"", &[&a]), STALE);
    // In the file, but not under this module.
    let b = registry("b 1.0.0");
    let text = lock(&[("app 0.1.0", &["a"]), (&a, &["b"]), (&b, &[])]);
    for section in [
        "dependencies",
        "dev-dependencies",
        "build-dependencies",
        "target.'cfg(windows)'.dependencies",
    ] {
        let manifest = app(&format!(
            "[dependencies]\na = \"1\"\n[{section}]\nb = \"1\"\n"
        ));
        if section != "dependencies" {
            assert_eq!(pair(&manifest, &text).state("Cargo.toml"), STALE);
        }
    }
}

#[test]
fn a_range_that_moved_is_stale() {
    let a = registry("a 1.2.0+build.5");
    let pre = registry("a 2.0.0-rc.1");
    for (range, package, want) in [
        ("1.2", &a, AGREES),
        ("=1.2.0", &a, AGREES),
        ("*", &a, AGREES),
        (">=1, <2", &a, AGREES),
        ("1.3", &a, STALE),
        ("2", &a, STALE),
        ("0.1", &a, STALE),
        ("<1.*", &a, STALE),
        (">1.*", &a, STALE),
        (">=0.*", &a, AGREES),
        ("1", &pre, STALE),
        ("2", &pre, STALE),
        ("2.0.0-rc.0", &pre, AGREES),
        // As text, `rc2` is above `rc10`.
        ("1.0.0-rc2", &registry("a 1.0.0-rc10"), STALE),
        ("1.0.0-rc10", &registry("a 1.0.0-rc2"), AGREES),
        ("1.0.0-rc2", &registry("a 1.0.0-rc3"), AGREES),
        ("1.0.0-rc.2", &registry("a 1.0.0-rc.10"), AGREES),
    ] {
        let got = state(&format!("a = \"{range}\""), &[package]);
        assert_eq!(got, want, "{range} for {package}");
    }
    assert_eq!(state("a = \"no range\"", &[&a]), NOT_COMPARED);
}

#[test]
fn a_crate_used_at_two_versions_needs_both() {
    let (one, two) = (registry("a 1.2.0"), registry("a 2.1.0"));
    let deps =
        |x: &str, y: &str| format!("a = \"{x}\"\na2 = {{ package = \"a\", version = \"{y}\" }}");
    let locked = [&one[..], &two[..]];
    assert_eq!(state(&deps("1", "2"), &locked), AGREES);
    assert_eq!(state(&deps("1", "3"), &locked), STALE);
    assert_eq!(state(&deps("0.9", "2"), &locked), STALE);
}

#[test]
fn a_rename_goes_by_the_crates_own_name() {
    let a = registry("real_name 1.2.0");
    let direct = "x = { package = \"real-name\", version = \"1\" }";
    assert_eq!(state(direct, &[&a]), AGREES);
    let text = lock(&[("app 0.1.0", &["real_name"]), (&a, &[])]);
    let inherited = |package: &str| {
        let manifest = app(&format!(
            "[workspace]\n[workspace.dependencies]\n\
             x = {{ package = \"{package}\", version = \"1\" }}\n[dependencies]\nx.workspace = true"
        ));
        pair(&manifest, &text).state("Cargo.toml")
    };
    assert_eq!(inherited("real_name"), AGREES);
    assert_eq!(inherited("x"), STALE);
}

#[test]
fn a_source_that_changed_its_kind_is_stale() {
    let registry = registry("a 1.2.0");
    let git = "a 1.2.0 git+https://host.example/a#0123";
    let path = "a 1.2.0";
    for (spec, fits, agrees) in [
        ("\"1\"", &registry[..], AGREES),
        ("{ git = \"https://host.example/a\" }", git, AGREES),
        ("{ path = \"a\" }", path, "read"),
        ("{ path = \"a\", version = \"1\" }", path, "read"),
    ] {
        for locked in [&registry[..], git, path] {
            let want = if locked == fits { agrees } else { STALE };
            let got = state(&format!("a = {spec}"), &[locked]);
            assert_eq!(got, want, "{spec} with {locked}");
        }
    }
    // Cargo finds no such version in the folder.
    let other = "a = { path = \"a\", version = \"9\" }";
    assert_eq!(state(other, &[path]), STALE);
}

#[test]
fn a_registry_that_plainly_differs_is_stale() {
    let crates_io = registry("a 1.2.0");
    let sparse = "a 1.2.0 sparse+https://index.crates.io/";
    let corp = "a 1.2.0 registry+https://corp.example/index";
    let corp_sparse = "a 1.2.0 sparse+https://corp.example/index/";
    let at = |url: &str| format!("{{ version = \"1\", registry-index = \"{url}\" }}");
    let named = |name: &str| format!("{{ version = \"1\", registry = \"{name}\" }}");
    for (spec, locked, want) in [
        ("\"1\"".to_string(), &crates_io[..], AGREES),
        ("\"1\"".to_string(), sparse, AGREES),
        ("\"1\"".to_string(), corp, STALE),
        (named("crates-io"), &crates_io, AGREES),
        (named("crates-io"), corp, STALE),
        (named("corp"), &crates_io, STALE),
        (named("corp"), sparse, STALE),
        // Neither file says what the name stands for.
        (named("corp"), corp, NOT_COMPARED),
        (named("corp"), corp_sparse, NOT_COMPARED),
        // Whatever it is, the range has to fit.
        (named("corp").replace("\"1\"", "\"2\""), corp, STALE),
        (at("https://corp.example/index"), corp, AGREES),
        (at("https://corp.example/index/"), corp, AGREES),
        (at("https://corp.example/other"), corp, STALE),
        (at("https://corp.example/index"), corp_sparse, STALE),
        (
            at("sparse+https://corp.example/index/"),
            corp_sparse,
            AGREES,
        ),
        (at("https://corp.example/index"), &crates_io, STALE),
        (
            at("https://github.com/rust-lang/crates.io-index"),
            &crates_io,
            AGREES,
        ),
        (
            "{ version = \"1\", registry = 7 }".into(),
            &crates_io,
            NOT_COMPARED,
        ),
        (
            "{ version = \"1\", registry-index = 7 }".into(),
            &crates_io,
            NOT_COMPARED,
        ),
    ] {
        let got = state(&format!("a = {spec}"), &[locked]);
        assert_eq!(got, want, "{spec} with {locked}");
    }
}

#[test]
fn a_git_source_is_compared_as_cargo_does() {
    for (spec, source, want) in [
        (
            "https://host.example/o/a",
            "https://host.example/o/a",
            AGREES,
        ),
        (
            "https://host.example/o/a/",
            "https://host.example/o/a",
            AGREES,
        ),
        (
            "https://host.example/o/a.git",
            "https://host.example/o/a",
            AGREES,
        ),
        (
            "https://HOST.example/o/a",
            "https://host.example/o/a",
            AGREES,
        ),
        (
            "https://host.example/O/a",
            "https://host.example/o/a",
            STALE,
        ),
        (
            "https://host.example/o/b",
            "https://host.example/o/a",
            STALE,
        ),
        (
            "ssh://git@host.example/o/a",
            "https://host.example/o/a",
            STALE,
        ),
        (
            "https://host.example:1/o/a",
            "https://host.example:2/o/a",
            STALE,
        ),
        // GitHub does not tell upper from lower case.
        (
            "http://github.com/O/A.git",
            "https://github.com/o/a",
            AGREES,
        ),
        ("https://github.com/o/b", "https://github.com/o/a", STALE),
    ] {
        let got = state(
            &format!("a = {{ git = \"{spec}\" }}"),
            &[&format!("a 1.0.0 git+{source}#0123")],
        );
        assert_eq!(got, want, "{spec} with {source}");
    }
}

thread_local! {
    /// How often an address was put in the form in which it is compared.
    pub(super) static FORMS_MADE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How often a declared name was.
    pub(crate) static NAMES_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How often the source of a patch was searched for the mark of an address.
    pub(super) static URLS_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Forms made for `declarations` that inherit one address, each compared
/// with `entries` of that crate, none of which is the one asked for.
fn forms_made(field: &str, source: &str, declarations: usize, entries: usize) -> usize {
    let url = "https://host.example/o/a";
    let targets: String = (0..declarations)
        .map(|i| format!("[target.'cfg(x{i})'.dependencies]\na.workspace = true\n"))
        .collect();
    let manifest = app(&format!(
        "[workspace.dependencies]\na = {{ version = \"9\", {field} = \"{url}\" }}\n{targets}"
    ));
    let ids: Vec<String> = (0..entries)
        .map(|i| {
            format!(
                "a 1.{i}.0 {source}+{url}{}",
                if source == "git" { "#0123" } else { "" }
            )
        })
        .collect();
    let names: Vec<String> = (0..entries).map(|i| format!("a 1.{i}.0")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut packages: Vec<Package<'_>> = vec![("app 0.1.0", &names)];
    packages.extend(ids.iter().map(|id| (id.as_str(), &[][..])));
    let lock = lock(&packages);
    FORMS_MADE.set(0);
    let got = pair(&manifest, &lock);
    // The ranges differ, so every entry was looked at.
    assert_eq!(got.state("Cargo.toml"), STALE);
    FORMS_MADE.get()
}

#[test]
fn each_declared_address_is_compared_once() {
    for (field, source) in [("git", "git"), ("registry-index", "registry")] {
        let one = forms_made(field, source, 1, 1);
        assert!(one > 0);
        // More declarations of the same address add nothing.
        assert_eq!(forms_made(field, source, 40, 1), one, "{field}");
        // More entries add one each, their own.
        assert_eq!(forms_made(field, source, 1, 30), one + 29, "{field}");
        assert_eq!(forms_made(field, source, 40, 30), one + 29, "{field}");
    }
}

/// The manifest of `app` with a declaration of `a` for each of these ranges,
/// inherited ones if there is only one range, and a lockfile with `entries`
/// versions of `a`. Nothing fits.
fn many_ranges(declarations: usize, all_different: bool, entries: usize) -> (String, String) {
    let mut manifest = app("[workspace.dependencies]\na = \"=2.0.0-rc.0, <3\"\n");
    for i in 0..declarations {
        manifest += &format!("[target.'cfg(x{i})'.dependencies]\n");
        manifest += &match all_different {
            true => format!("a = \"=2.0.0-rc.{}, <3\"\n", 1000 + i),
            false => "a.workspace = true\n".to_string(),
        };
    }
    let ids: Vec<String> = (0..entries)
        .map(|i| registry(&format!("a 2.0.0-rc.{}", i + 1)))
        .collect();
    let names: Vec<String> = (0..entries)
        .map(|i| format!("a 2.0.0-rc.{}", i + 1))
        .collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut packages: Vec<Package<'_>> = vec![("app 0.1.0", &names)];
    packages.extend(ids.iter().map(|id| (id.as_str(), &[][..])));
    (manifest, lock(&packages))
}

#[test]
fn a_range_is_compared_once_with_each_version() {
    use crate::facts::locks::join::COMPARED;
    let compared = |declarations, all_different, entries| {
        let (manifest, lock) = many_ranges(declarations, all_different, entries);
        COMPARED.set(0);
        assert_eq!(pair(&manifest, &lock).state("Cargo.toml"), STALE);
        COMPARED.get()
    };
    assert_eq!(compared(1, false, 30), 30);
    assert_eq!(compared(40, false, 30), 30);
    // Another range is another question.
    assert_eq!(compared(40, true, 30), 40 * 30);
}

/// The package `app` alone, with these declarations.
fn alone(declared: Vec<Declared<'_>>) -> Covered<'_> {
    Covered {
        packages: vec![super::Package {
            name: Some("app"),
            version: Some("0.1.0"),
            in_full: true,
            known: true,
            has_choices: false,
            tests_itself: false,
            held: Held::Always,
            declares: !declared.is_empty(),
            declared,
        }],
        patches: Vec::new(),
        has_replace: false,
        all_known: true,
        modules: vec![Module {
            module: ModuleIdx(0),
            package: 0,
            in_force: true,
        }],
    }
}

/// The state of a package with these ranges of `a`, compared with entries of
/// these versions under these caps, and how many comparisons and parsed texts
/// that took.
fn compared_under(ranges: &[&str], versions: &[&str], caps: &LockCaps) -> (String, usize, usize) {
    use crate::facts::locks::join::{COMPARED, PARSED};
    let ids: Vec<String> = versions
        .iter()
        .map(|v| registry(&format!("a {v}")))
        .collect();
    let names: Vec<String> = versions.iter().map(|v| format!("a {v}")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut packages: Vec<Package<'_>> = vec![("app 0.1.0", &names)];
    packages.extend(ids.iter().map(|id| (id.as_str(), &[][..])));
    let file = SourceFile {
        path: "Cargo.lock".into(),
        blob_oid: "b1".into(),
        kind: crate::parser::FileKind::Lockfile,
        bytes: lock(&packages).into_bytes(),
    };
    let declared = ranges.iter().map(|range| Declared {
        name: "a",
        wants: Wants::Crate {
            range: Some(range),
            from: From::Registry(Index::CratesIo),
        },
    });
    let app = alone(declared.collect());
    COMPARED.set(0);
    PARSED.set(0);
    let got = occurrence(&file, &app, &Limits::DEFAULT, caps);
    let state = got.modules[0].state;
    let state = [
        Some(state.state().as_str()),
        state.reason().map(|r| r.as_str()),
    ];
    let state: Vec<&str> = state.into_iter().flatten().collect();
    (state.join(" "), COMPARED.get(), PARSED.get())
}

#[test]
fn the_comparisons_of_a_lockfile_are_capped() {
    let versions: Vec<String> = (10..30).map(|i| format!("1.{i}.0")).collect();
    let versions: Vec<&str> = versions.iter().map(String::as_str).collect();
    // Each of them takes the last entry.
    let ranges: Vec<String> = (0..50).map(|i| format!("^1.29, <{}", i + 2)).collect();
    let ranges: Vec<&str> = ranges.iter().map(String::as_str).collect();
    let under = |comparisons| {
        let caps = LockCaps {
            comparisons,
            ..LockCaps::DEFAULT
        };
        compared_under(&ranges, &versions, &caps)
    };
    // Each text is parsed once, though there are 1,000 pairs. All of them are
    // met, and nothing asks for the other entries.
    assert_eq!(under(1000), (STALE.into(), 1000, 70));
    // One too few, and a declaration is said not to be compared.
    assert_eq!(under(999), (NOT_COMPARED.into(), 999, 70));
    assert_eq!(under(0), (NOT_COMPARED.into(), 0, 70));
}

/// The share of a lockfile grows with its declarations and its entries.
#[test]
fn the_share_of_a_lockfile_counts_declarations_and_entries() {
    let compared = |ranges: &[&str], versions: &[&str]| {
        let caps = LockCaps {
            candidates: 4,
            ..LockCaps::DEFAULT
        };
        compared_under(ranges, versions, &caps).1
    };
    let versions = ["1.0.0", "1.1.0", "1.2.0", "1.3.0"];
    let ranges: Vec<String> = (0..40).map(|i| format!("=2.{i}.0")).collect();
    let ranges: Vec<&str> = ranges.iter().map(String::as_str).collect();
    // The module's own entry is one more. 4 for each of 40 + 5, of 160.
    assert_eq!(compared(&ranges, &versions), 160);
    let long: Vec<String> = (0..10)
        .map(|i| [&format!(">=2.{i}.0")[..]; 16].join(",    "))
        .collect();
    let long: Vec<&str> = long.iter().map(String::as_str).collect();
    let cost = 1 + (long[0].len() + 5) / 64;
    let share = |declared: usize| 4 * (declared + 5) / cost;
    assert_eq!(compared(&long, &versions), share(10));
}

/// Texts that are long use up more: a comparison of them takes longer. And a
/// small lockfile has a small share.
#[test]
fn a_comparison_that_takes_longer_counts_for_more() {
    let nested = |i: usize| format!("^1.0.0-{}{i}", "1-".repeat(120));
    let ranges: Vec<String> = (1000..1200).map(nested).collect();
    let ranges: Vec<&str> = ranges.iter().map(String::as_str).collect();
    let versions: Vec<String> = (0..60)
        .map(|i| format!("1.0.0-{}{i}", "1-".repeat(100)))
        .collect();
    let versions: Vec<&str> = versions.iter().map(String::as_str).collect();
    let (state, compared, _) = compared_under(&ranges, &versions, &LockCaps::DEFAULT);
    assert_eq!(state, NOT_COMPARED);
    // Of 12,000 pairs, 64 for each declaration and entry, at 8 each.
    let cost = 1 + (ranges[0].len() + versions[0].len()) / 64;
    assert_eq!((cost, compared), (8, 64 * (200 + 61) / 8));
}

#[test]
fn a_branch_a_tag_or_a_commit_that_changed_is_stale() {
    let url = "https://host.example/a";
    let all = [
        ("", ""),
        (", branch = \"main\"", "?branch=main"),
        (", branch = \"dev/x\"", "?branch=dev%2Fx"),
        (", tag = \"main\"", "?tag=main"),
        (", tag = \"v1\"", "?tag=v1"),
        (", rev = \"0123\"", "?rev=0123"),
    ];
    for (spec, ours) in all {
        for (_, theirs) in all {
            let got = state(
                &format!("a = {{ git = \"{url}\"{spec} }}"),
                &[&format!("a 1.0.0 git+{url}{theirs}#0123456")],
            );
            let want = if ours == theirs { AGREES } else { STALE };
            assert_eq!(got, want, "{spec} with {theirs}");
        }
    }
    // Before version 4 the name was written as it is.
    let plain = format!("a 1.0.0 git+{url}?branch=dev/x#0123456");
    let spec = format!("a = {{ git = \"{url}\", branch = \"dev/x\" }}");
    assert_eq!(state(&spec, &[&plain]), AGREES);
    // A range is checked as well.
    let spec = format!("a = {{ git = \"{url}\", version = \"2\" }}");
    assert_eq!(
        state(&spec, &[&format!("a 1.0.0 git+{url}#0123456")]),
        STALE
    );
}

#[test]
fn the_master_branch_equals_none_only_without_a_version_field() {
    let url = "https://host.example/a";
    for (spec, source) in [("", "?branch=master"), (", branch = \"master\"", "")] {
        let manifest = app(&format!("[dependencies]\na = {{ git = \"{url}\"{spec} }}"));
        let package = format!("a 1.0.0 git+{url}{source}#0123");
        let packages: [Package<'_>; 2] = [("app 0.1.0", &["a"]), (&package, &[])];
        let state = |text: &str| pair(&manifest, text).state("Cargo.toml");
        assert_eq!(state(&unversioned(&packages)), AGREES, "{spec}");
        assert_eq!(state(&lock(&packages)), STALE, "{spec}");
    }
}

/// Cargo states no source for a package in a folder. A file that does is not
/// a reason to take it for one of a registry.
#[test]
fn a_folder_is_no_registry() {
    for spec in [
        "{ version = \"1\", registry = \"mine\" }",
        "{ version = \"1\", registry-index = \"file:///x\" }",
        "\"1\"",
    ] {
        let got = state(&format!("a = {spec}"), &["a 1.0.0 path+file:///x"]);
        assert_eq!(got, STALE, "{spec}");
    }
    let index = "{ version = \"1\", registry-index = \"path+file:///x\" }";
    let got = state(&format!("a = {index}"), &["a 1.0.0 path+file:///x"]);
    assert_eq!(got, STALE);
}

#[test]
fn a_patched_crate_comes_from_its_patch() {
    let text = lock(&[("app 0.1.0", &["a"]), ("a 1.2.0", &[])]);
    for (patch, want) in [
        ("", STALE),
        ("[patch.crates-io]\na = { path = \"a\" }", AGREES),
        (
            "[patch.crates-io]\ny = { package = \"a\", path = \"a\" }",
            AGREES,
        ),
        // That is not where it is asked for.
        (
            "[patch.\"https://host.example/x\"]\ny = { package = \"a\", path = \"a\" }",
            STALE,
        ),
        ("[patch.crates-io]\nb = { path = \"a\" }", STALE),
        ("[replace]\n\"a:1.2.0\" = { path = \"a\" }", NOT_COMPARED),
    ] {
        let of = |range: &str| {
            let manifest = app(&format!("[dependencies]\na = \"{range}\"\n{patch}"));
            with_a(&manifest, &text)
        };
        assert_eq!(of("1"), want, "{patch}");
        // It still has to be the version asked for.
        let other = if want == NOT_COMPARED { want } else { STALE };
        assert_eq!(of("2"), other, "{patch}");
    }
}

/// A patch says where a crate can come from, not what the name of a registry
/// stands for.
#[test]
fn a_patched_crate_of_a_named_registry_is_not_compared() {
    let unused = "\n[[patch.unused]]\nname = \"a\"\nversion = \"1.2.0\"\n";
    let of = |source: &str, registry: &str| {
        let a = format!("a 1.2.0{source}");
        let mut text = lock(&[("app 0.1.0", &["a"]), (&a, &[])]);
        if !source.is_empty() {
            text += unused;
        }
        let manifest = app(&format!(
            "[dependencies]\na = {{ version = \"1\"{registry} }}\n\
             [patch.crates-io]\na = {{ path = \"a\" }}"
        ));
        with_a(&manifest, &text)
    };
    let corp = " registry+https://corp.example/index";
    assert_eq!(of(corp, ", registry = \"mine\""), NOT_COMPARED);
    // It is one of crates.io that is patched, and no other one.
    assert_eq!(of("", ", registry = \"mine\""), STALE);
    assert_eq!(of("", ""), AGREES);
    assert_eq!(of(corp, ""), STALE);
}

/// A name that many declarations inherit is put in the form in which names
/// are compared once.
#[test]
fn each_inherited_name_is_read_once() {
    let of = |declarations: usize, patch: &str| {
        let uses: String = (0..declarations)
            .map(|i| format!("[target.t{i}.dependencies]\nx.workspace = true\n"))
            .collect();
        let manifest = app(&format!(
            "[workspace.dependencies]\nx = {{ package = \"A_a\", version = \"1\" }}\n\
             {uses}{patch}"
        ));
        let a = registry("A_a 1.0.0");
        let mut text = lock(&[("app 0.1.0", &["A_a"]), (&a, &[])]);
        if !patch.is_empty() {
            text += "\n[[patch.unused]]\nname = \"a\"\nversion = \"1.2.0\"\n";
        }
        NAMES_READ.set(0);
        assert_eq!(with_a(&manifest, &text), AGREES);
        NAMES_READ.get()
    };
    // That of the patch is looked up among the entries and the unused ones.
    for (patch, times) in [("", 1), ("[patch.crates-io]\na = { path = \"a\" }", 3)] {
        assert_eq!(of(1, patch), times);
        assert_eq!(of(50, patch), times);
    }
}

#[test]
fn the_crate_itself_for_its_tests_needs_nothing() {
    let text = lock(&[("app 0.1.0", &[])]);
    let own = app("[dev-dependencies]\napp = { path = \".\", features = [\"x\"] }");
    assert_eq!(pair(&own, &text).state("Cargo.toml"), "read");
    let other = app("[dev-dependencies]\napp = { path = \"app\" }");
    assert_eq!(pair(&other, &text).state("Cargo.toml"), NOT_COMPARED);
    // Only for its tests.
    let normal = app("[dependencies]\napp = { path = \".\" }");
    assert_eq!(pair(&normal, &text).state("Cargo.toml"), STALE);
    // Cargo lists it. Without it nothing else is missing.
    let listed = lock(&[("app 0.1.0", &["app"])]);
    for fields in ["", ", features = [\"x\"]", ", default-features = false"] {
        for section in ["dev-dependencies", "target.'cfg(unix)'.dev-dependencies"] {
            let own = app(&format!("[{section}]\napp = {{ path = \".\"{fields} }}"));
            let got = pair(&own, &listed).state("Cargo.toml");
            assert_eq!(got, "read", "{section}{fields}");
        }
    }
    let renamed = app("[dev-dependencies]\nme = { path = \".\", package = \"app\" }");
    assert_eq!(pair(&renamed, &listed).state("Cargo.toml"), "read");
    // Nobody asks for it.
    assert_eq!(pair(&app(""), &listed).state("Cargo.toml"), STALE);
    // It does not hide what else is listed and not asked for.
    let more = lock(&[("app 0.1.0", &["app", "lib"]), ("lib 0.1.0", &[])]);
    assert_eq!(pair(&own, &more).state("Cargo.toml"), STALE);
    // Of a package that is no member Cargo does not lock it.
    let itself = "[dev-dependencies]\nlib = { path = \".\" }";
    assert_eq!(fuzz("", itself, &[], &[]), "read");
    assert_eq!(fuzz("", itself, &["lib"], &[]), STALE);
    // An inherited path starts at the workspace.
    let got = join(&[
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"app\"]\n[workspace.dependencies]\napp = { path = \"app\" }\n",
        ),
        (
            "app/Cargo.toml",
            &app("[dev-dependencies]\napp.workspace = true"),
        ),
        ("Cargo.lock", &text),
    ]);
    assert_eq!(got.state("app/Cargo.toml"), "read");
}

#[test]
fn what_a_field_should_not_hold_is_not_compared() {
    let a = registry("a 1.2.0");
    for spec in [
        "{ version = 1 }",
        "{ version = \"1\", package = 7 }",
        "{ version = \"1\", git = true }",
        "{ version = \"1\", workspace = \"yes\" }",
    ] {
        assert_eq!(state(&format!("a = {spec}"), &[&a]), NOT_COMPARED, "{spec}");
    }
    // Also in what a member inherits.
    let inherited = app(
        "[workspace]\n[workspace.dependencies]\na = { version = 1 }\n\
         [dependencies]\na.workspace = true",
    );
    let text = lock(&[("app 0.1.0", &["a"]), (&a, &[])]);
    assert_eq!(pair(&inherited, &text).state("Cargo.toml"), NOT_COMPARED);
}

#[test]
fn a_manifest_that_was_not_read_in_full_says_so_first() {
    let a = registry("a 1.2.0");
    let text = lock(&[("app 0.1.0", &["a"]), (&a, &[])]);
    for rest in [
        "[dependencies]\na = \"1\"\nb = 7",
        "[dependencies]\na.workspace = true",
        "dependencies = 7",
        "target = 7",
        "[target]\nx = 7",
        "[target.x]\ndev-dependencies = \"a\"",
        "dev-dependencies = 7",
        "dev_dependencies = 7",
        "build-dependencies = 7",
        "build_dependencies = 7",
    ] {
        // Keys of the `[package]` table are not the manifest's.
        let manifest = match rest.split_once(" = 7") {
            Some((k, _)) if !k.contains('[') => format!("{k} = 7\n{}", app("")),
            _ => app(rest),
        };
        assert_eq!(
            pair(&manifest, &text).state("Cargo.toml"),
            "partial manifest_not_read",
            "{rest}"
        );
    }
}

#[test]
fn a_lockfile_that_is_not_read_says_nothing_of_its_modules() {
    let manifest = app("[dependencies]\na = \"1\"");
    for text in ["version = 9\n", "[[package\n", ""] {
        let got = pair(&manifest, text);
        assert_eq!(got.state("Cargo.toml"), "not_read", "{text:?}");
        assert_eq!(pair(&app(""), text).state("Cargo.toml"), "read");
        assert_eq!(got.0.locks.len(), 1);
    }
}

#[test]
fn a_file_cut_after_a_line_is_noticed() {
    // Whatever is cut off, either the module's own entry is gone, or one of
    // its dependencies, or the file is not read in full.
    let a = registry("a 1.2.0");
    let b = registry("b 1.0.0");
    let text = lock(&[(&a, &["b"]), ("app 0.1.0", &["a", "b"]), (&b, &[])]);
    let manifest = app("[dependencies]\na = \"1\"\nb = \"1\"");
    assert_eq!(pair(&manifest, &text).state("Cargo.toml"), AGREES);
    let source_of_b = text.trim_end().rfind('\n').unwrap() + 1;
    let mut cuts = 0;
    for (at, _) in text.match_indices('\n') {
        let cut = &text[..at + 1];
        if cut.len() == text.len() {
            continue;
        }
        cuts += 1;
        let got = pair(&manifest, cut).state("Cargo.toml");
        assert!(!agrees(&got), "{cut}");
    }
    assert!(cuts > 10 && source_of_b < text.len());
}

#[test]
fn every_lockfile_has_an_occurrence() {
    let a = registry("a 1.2.0");
    let text = lock(&[("app 0.1.0", &["a"]), (&a, &[])]);
    let manifest = app("[dependencies]\na = \"1\"");
    let got = join(&[
        ("orphan/Cargo.lock", &text),
        ("alone/Cargo.toml", &manifest),
        ("x/Cargo.toml", &manifest),
        ("x/Cargo.lock", &text),
    ]);
    let paths: Vec<_> = got.0.locks.iter().map(|l| l.path.as_str()).collect();
    assert_eq!(paths, ["orphan/Cargo.lock", "x/Cargo.lock"]);
    assert_eq!(got.lockfile("alone/Cargo.toml"), "none");
    assert_eq!(got.lockfile("x/Cargo.toml"), "x/Cargo.lock");
    assert_eq!(got.state("x/Cargo.toml"), AGREES);
}

#[test]
fn no_address_is_kept() {
    let url = "https://user:secret@host.example/secret/a";
    let manifest = app(&format!("[dependencies]\na = {{ git = \"{url}\" }}"));
    let package = format!("a 1.0.0 git+{url}?rev=secret#0123");
    let got = pair(&manifest, &lock(&[("app 0.1.0", &["a"]), (&package, &[])]));
    assert_eq!(got.state("Cargo.toml"), STALE);
    assert!(!format!("{:?}", got.0.locks).contains("secret"));
}

#[test]
fn a_crate_at_too_many_versions_is_not_compared() {
    let at = |n: usize| {
        let all: Vec<String> = (0..n).map(|i| registry(&format!("a 1.0.{i}"))).collect();
        let all: Vec<&str> = all.iter().map(String::as_str).collect();
        state("a = \"=1.0.0\"", &all)
    };
    let cap = LockCaps::DEFAULT.candidates;
    // Nothing asks for the others.
    assert_eq!(at(cap), STALE);
    assert_eq!(at(cap + 1), NOT_COMPARED);
}

#[test]
fn a_module_with_too_many_namesakes_has_no_entry() {
    let at = |n: usize| {
        let all: Vec<String> = (0..n).map(|i| format!("app 0.{}.0", i + 1)).collect();
        let packages: Vec<Package<'_>> = all.iter().map(|p| (p.as_str(), &[][..])).collect();
        let manifest = app("[build-dependencies]\napp2 = \"1\"");
        pair(&manifest, &lock(&packages)).state("Cargo.toml")
    };
    let cap = LockCaps::DEFAULT.candidates;
    // It is found, and lacks what the manifest declares.
    assert_eq!(at(cap), STALE);
    assert_eq!(at(cap + 1), NO_ENTRY);
}

#[test]
fn without_edges_nothing_is_compared() {
    let a = registry("a 1.2.0");
    let file = SourceFile {
        path: "Cargo.lock".into(),
        blob_oid: "b1".into(),
        kind: crate::parser::FileKind::Lockfile,
        bytes: lock(&[("app 0.1.0", &["a"]), (&a, &[])]).into_bytes(),
    };
    let state = |edges| {
        let caps = LockCaps {
            edges,
            ..LockCaps::DEFAULT
        };
        let app = alone(vec![Declared {
            name: "a",
            wants: Wants::Crate {
                range: Some("1"),
                from: From::Registry(Index::CratesIo),
            },
        }]);
        occurrence(&file, &app, &Limits::DEFAULT, &caps).modules[0].state
    };
    assert_eq!(
        state(1).reason().map(|r| r.as_str()),
        Some("features_not_recorded")
    );
    assert_eq!(
        state(0).reason().map(|r| r.as_str()),
        Some("declaration_not_compared")
    );
}

/// A crate needs one that the lockfile does not have, or not in a form that is
/// read. Whoever reaches it lacks that, and nobody else.
#[test]
fn who_reaches_a_gap_is_partial() {
    let (a, b, c) = (
        registry("a 1.2.0"),
        registry("b 1.0.0"),
        registry("c 1.0.0"),
    );
    // The states of `x` and `y`, which need `a` and `b`.
    let of = |b_needs: &[&str], c: Option<(&str, &[&str])>, change: (&str, &str)| {
        let mut all: Vec<Package<'_>> = vec![(&a, &[]), (&b, b_needs)];
        all.extend(c);
        all.extend([("x 0.1.0", &["a"][..]), ("y 0.1.0", &["b"][..])]);
        let lock = lock(&all);
        assert!(lock.contains(change.0));
        let lock = lock.replacen(change.0, change.1, 1);
        let member = |name: &str, needs: &str| {
            format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n\
                 [dependencies]\n{needs} = \"1\"\n"
            )
        };
        let got = join(&[
            ("Cargo.toml", "[workspace]\nmembers = [\"x\", \"y\"]\n"),
            ("Cargo.lock", &lock),
            ("x/Cargo.toml", &member("x", "a")),
            ("y/Cargo.toml", &member("y", "b")),
        ]);
        [got.state("x/Cargo.toml"), got.state("y/Cargo.toml")]
    };
    let gap = [AGREES, MISSING];
    assert_eq!(of(&["c"], Some((&c, &[])), ("", "")), [AGREES, AGREES]);
    assert_eq!(of(&["c"], None, ("", "")), gap);
    // Another version of it is there, or it needs one itself.
    assert_eq!(of(&["c 2.0.0"], Some((&c, &[])), ("", "")), gap);
    assert_eq!(of(&["c"], Some((&c, &["d"])), ("", "")), gap);
    // The entry is there and cannot be read.
    let broken = (
        "name = \"c\"\nversion = \"1.0.0\"",
        "name = \"c\"\nversion = 7",
    );
    assert_eq!(of(&["c"], Some((&c, &[])), broken), gap);
    // What it needs cannot be read.
    for wrong in ["7", "[7]"] {
        let broken = ("dependencies = [\"c\"]", format!("dependencies = {wrong}"));
        assert_eq!(of(&["c"], None, (broken.0, &broken.1)), gap, "{wrong}");
    }
}

// ------------------------------------------- what the other manifests say

/// A crate with fuzz targets: a package `fuzz` with a workspace and a
/// lockfile of its own that depends on the package `lib` above it, with these
/// fields. `lib` has this after its `[package]` table and is locked with
/// these dependencies.
fn fuzz(fields: &str, lib: &str, locked: &[&str], more: &[(&str, &str)]) -> String {
    let a = registry("a 1.2.0");
    let text = lock(&[
        (&a, &[]),
        ("fuzz 0.0.0", &["lib"]),
        ("lib 0.1.0", locked),
        ("util 0.1.0", &[]),
    ]);
    let text = match more.iter().any(|(p, _)| *p == "util/Cargo.toml") {
        true => text,
        false => text.replace("\n[[package]]\nname = \"util\"\nversion = \"0.1.0\"\n", ""),
    };
    let fuzz = format!(
        "[package]\nname = \"fuzz\"\nversion = \"0.0.0\"\n[workspace]\n\
         [dependencies]\nlib = {{ path = \"..\"{fields} }}\n"
    );
    let lib = format!("[package]\nname = \"lib\"\nversion = \"0.1.0\"\n{lib}\n");
    let mut files = vec![
        ("Cargo.toml", &lib[..]),
        ("fuzz/Cargo.toml", &fuzz),
        ("fuzz/Cargo.lock", &text),
    ];
    files.extend(more);
    join(&files).state("fuzz/Cargo.toml")
}

#[test]
fn a_package_outside_the_workspace_has_to_agree() {
    let needs = "[dependencies]\na = \"1\"";
    assert_eq!(fuzz("", needs, &["a"], &[]), AGREES);
    assert_eq!(fuzz("", needs, &[], &[]), STALE);
    assert_eq!(fuzz("", "", &["a"], &[]), STALE);
    assert_eq!(fuzz("", "[build-dependencies]\na = \"1\"", &[], &[]), STALE);
    // Of such a package Cargo does not lock what only its tests need.
    assert_eq!(fuzz("", "[dev-dependencies]\na = \"1\"", &[], &[]), "read");
    // It asks for a version of the package.
    assert_eq!(fuzz(", version = \"0.1\"", "", &[], &[]), "read");
    assert_eq!(fuzz(", version = \"0.2\"", "", &[], &[]), STALE);
    // Through another one.
    let util = "[package]\nname = \"util\"\nversion = \"0.1.0\"\n";
    let through = "[dependencies]\nutil = { path = \"util\" }";
    let with = |util: &str| fuzz("", through, &["util"], &[("util/Cargo.toml", util)]);
    assert_eq!(with(util), "read");
    assert_eq!(with(&format!("{util}{needs}")), STALE);
    assert_eq!(with("[package\n"), NOT_COMPARED);
    let gone = "[dependencies]\nutil = { path = \"../util\" }";
    assert_eq!(fuzz("", gone, &[], &[]), STALE);
}

#[test]
fn what_features_turn_on_has_to_be_locked() {
    let lib = |features: &str| {
        format!(
            "[dependencies]\na = {{ version = \"1\", optional = true }}\n[features]\n{features}"
        )
    };
    for (fields, features, on) in [
        ("", "", false),
        (", features = [\"a\"]", "", true),
        ("", "default = [\"a\"]", true),
        ("", "default = [\"x\"]\nx = [\"dep:a\"]", true),
        (", default-features = false", "default = [\"a\"]", false),
        ("", "x = [\"dep:a\"]", false),
        (", features = [\"x\"]", "x = [\"y\"]\ny = [\"dep:a\"]", true),
        // Cargo locks what is turned on only together with something else.
        (", features = [\"x\"]", "x = [\"a?/y\"]", true),
    ] {
        let lib = lib(features);
        let (with, without) = if on { (AGREES, STALE) } else { (STALE, "read") };
        assert_eq!(fuzz(fields, &lib, &["a"], &[]), with, "{fields} {features}");
        assert_eq!(fuzz(fields, &lib, &[], &[]), without, "{fields} {features}");
    }
    // Cargo refuses these.
    for (fields, features) in [
        (", features = [\"none\"]", ""),
        (", features = [\"a\"]", "x = [\"dep:a\"]"),
        ("", "x = [\"none\"]"),
        ("", "x = [\"dep:none\"]"),
        ("", "x = [\"none/y\"]"),
        ("", "x = 7"),
    ] {
        let got = fuzz(fields, &lib(features), &[], &[]);
        assert!(!agrees(&got), "{fields} {features}");
    }
}

/// `x?/y` turns on `y` of `x`, and unlike `x/y` not the feature that goes by
/// the name of `x`. In the lockfile `x` is there with both.
#[test]
fn a_weak_feature_does_not_turn_on_the_one_of_that_name() {
    let of = |feature: &str, locked: &[&str]| {
        let lib = format!(
            "[dependencies]\nutil = {{ path = \"util\", optional = true }}\n\
             a = {{ version = \"1\", optional = true }}\n\
             [features]\nx = [\"{feature}\"]\nutil = [\"dep:util\", \"dep:a\"]"
        );
        let util = "[package]\nname = \"util\"\nversion = \"0.1.0\"\n[features]\non = []\n";
        let more = [("util/Cargo.toml", util)];
        fuzz(", features = [\"x\"]", &lib, locked, &more)
    };
    assert_eq!(of("util/on", &["a", "util"]), AGREES);
    assert_eq!(of("util/on", &["util"]), STALE);
    assert_eq!(of("util?/on", &["util"]), "read");
    assert_eq!(of("util?/on", &["a", "util"]), STALE);
}

/// Named as `dep:a` somewhere, `a` is no feature by itself, and Cargo refuses
/// whoever asks for it.
#[test]
fn a_dependency_that_is_named_with_dep_is_no_feature() {
    let lib = |features: &str| {
        format!(
            "[dependencies]\na = {{ version = \"1\", optional = true }}\n[features]\n{features}"
        )
    };
    let asks = ", features = [\"a\"]";
    assert_eq!(fuzz(asks, &lib(""), &["a"], &[]), AGREES);
    let named = lib("x = [\"dep:a\"]");
    assert_eq!(fuzz(asks, &named, &["a"], &[]), NOT_COMPARED);
    // In the same manifest.
    assert_eq!(fuzz("", &lib("y = [\"a\"]"), &[], &[]), "read");
    let both = lib("x = [\"dep:a\"]\ny = [\"a\"]");
    assert_eq!(fuzz("", &both, &[], &[]), NOT_COMPARED);
}

/// A feature turns on the optional dependency and not the one for tests that
/// has the same key: of a package that is no member Cargo does not lock it.
#[test]
fn a_feature_turns_on_no_dependency_for_tests() {
    let lib = "[dependencies]\na = { version = \"1\", optional = true }\n\
               [dev-dependencies]\na = \"2\"\n[features]\nx = [\"dep:a\"]";
    assert_eq!(fuzz(", features = [\"x\"]", lib, &["a"], &[]), AGREES);
}

/// Whether the default features of a package are on goes by the workspace's
/// entry, and the package that inherits it can only turn them on.
#[test]
fn inherited_default_features_decide_on_what_is_locked() {
    let of = |ws: &str, own: &str, locked: &[&str]| {
        let a = registry("a 1.2.0");
        let mut packages: Vec<Package<'_>> = vec![("app 0.1.0", &["lib"]), ("lib 0.1.0", locked)];
        packages.extend((!locked.is_empty()).then_some((&a[..], &[][..])));
        let lib = "[package]\nname = \"lib\"\nversion = \"0.1.0\"\n\
                   [dependencies]\na = { version = \"1\", optional = true }\n\
                   [features]\ndefault = [\"a\"]\n";
        let ws = format!(
            "[workspace]\nmembers = [\"m\"]\nexclude = [\"lib\"]\n\
             [workspace.dependencies]\nlib = {{ path = \"lib\"{ws} }}\n"
        );
        let m = app(&format!(
            "[dependencies]\nlib = {{ workspace = true{own} }}"
        ));
        join(&[
            ("Cargo.toml", &ws),
            ("Cargo.lock", &lock(&packages)),
            ("m/Cargo.toml", &m),
            ("lib/Cargo.toml", lib),
        ])
        .state("m/Cargo.toml")
    };
    let (on, off) = (", default-features = true", ", default-features = false");
    for (ws, own, is_on) in [
        ("", "", true),
        ("", off, true),
        (off, "", false),
        (off, on, true),
        (off, off, false),
    ] {
        let (with, without) = if is_on {
            (AGREES, STALE)
        } else {
            (STALE, "read")
        };
        assert_eq!(of(ws, own, &["a"]), with, "{ws} {own}");
        assert_eq!(of(ws, own, &[]), without, "{ws} {own}");
    }
}

/// It is not clear whether `x` is a member. That does not matter unless what
/// is locked of it goes by that: what is for its tests or optional, and what
/// it takes from the workspace.
#[test]
fn a_package_whose_workspace_is_unclear_can_still_be_known() {
    let a = registry("a 1.2.0");
    let of = |needs: &str| {
        let text = lock(&[("app 0.1.0", &["x"]), ("x 0.1.0", &["a"]), (&a, &[])]);
        let root = app("[dependencies]\nx = { path = \"vendor/x\" }\n\
             [workspace]\nexclude = ['vendor\\x']\n[workspace.dependencies]\na = \"1\"");
        let x = format!("[package]\nname = \"x\"\nversion = \"0.1.0\"\n{needs}\n");
        join(&[
            ("Cargo.toml", &root[..]),
            ("Cargo.lock", &text),
            ("vendor/x/Cargo.toml", &x),
        ])
        .state("Cargo.toml")
    };
    assert_eq!(of("[dependencies]\na = \"1\""), AGREES);
    for needs in [
        "[dev-dependencies]\na = \"1\"",
        "[dependencies]\na = { version = \"1\", optional = true }",
        "[dependencies]\na.workspace = true",
    ] {
        assert_eq!(of(needs), NOT_COMPARED, "{needs}");
    }
}

/// Whatever features are asked for: the lockfile does not say for which it was
/// made.
#[test]
fn features_of_a_crate_that_is_not_here_have_one_reason() {
    let a = registry("a 1.2.0");
    for (spec, want) in [
        ("{ version = \"1\", features = [] }", AGREES),
        ("{ version = \"1\", default-features = true }", AGREES),
        ("{ version = \"1\", features = [\"x\"] }", AGREES),
        ("{ version = \"1\", default-features = false }", AGREES),
        // Cargo refuses it.
        ("{ version = \"1\", features = [7] }", NOT_COMPARED),
        ("{ path = \"a\", base = \"b\" }", NOT_COMPARED),
    ] {
        assert_eq!(state(&format!("a = {spec}"), &[&a]), want, "{spec}");
    }
    let of = |features: &str| state(&format!("a = \"1\"\n[features]\n{features}"), &[&a]);
    assert_eq!(of("x = []"), AGREES);
    assert_eq!(of("x = [\"a/y\"]"), AGREES);
    // Those that a package inherits count together with its own.
    let inherits = |ws: &str, own: &str| {
        let manifest = app(&format!(
            "[workspace.dependencies]\na = {{ version = \"1\"{ws} }}\n\
             [dependencies]\na = {{ workspace = true{own} }}"
        ));
        with_a(&manifest, &lock(&[("app 0.1.0", &["a"]), (&a, &[])]))
    };
    let off = ", default-features = false";
    assert_eq!(inherits("", ""), AGREES);
    assert_eq!(inherits(off, ""), AGREES);
    assert_eq!(inherits(off, ", default-features = true"), AGREES);
    assert_eq!(inherits("", off), AGREES);
    assert_eq!(inherits(", features = [\"x\"]", ""), AGREES);
    assert_eq!(inherits("", ", features = [\"x\"]"), AGREES);
}

#[test]
fn a_dependency_that_is_gone_is_stale() {
    let (a, b) = (registry("a 1.2.0"), registry("b 1.0.0"));
    assert_eq!(state("a = \"1\"\nb = \"1\"", &[&a, &b]), AGREES);
    assert_eq!(state("a = \"1\"", &[&a, &b]), STALE);
    assert_eq!(state("", &[&a]), STALE);
    // Another version of one that is still there.
    let two = registry("a 2.0.0");
    let both = "a = \"1\"\nb = { package = \"a\", version = \"2\" }";
    assert_eq!(state(both, &[&a, &two]), AGREES);
    assert_eq!(state("a = \"1\"", &[&a, &two]), STALE);
    // The second one can be met by either.
    let open = "a = \"1\"\nb = { package = \"a\", version = \">=1\" }";
    assert_eq!(state(open, &[&a, &two]), NOT_COMPARED);
    assert_eq!(state(open, &[&a]), AGREES);
}

/// One declaration that cannot be compared leaves the others open neither for
/// what they ask nor for what is listed and gone.
#[test]
fn a_dependency_that_is_gone_is_stale_beside_one_that_is_not_compared() {
    let (a, b) = (registry("a 1.2.0"), registry("b 1.0.0"));
    let named = "a = { version = \"1\", registry = \"mine\" }";
    let other = "a 1.2.0 registry+https://registry.example/index";
    assert_eq!(state(named, &[other]), NOT_COMPARED);
    assert_eq!(state(named, &[other, &b]), STALE);
    assert_eq!(
        state(&format!("{named}\nb = \"1\""), &[other, &b]),
        NOT_COMPARED
    );
    // What the open one can stand for is left open.
    let two = "a 2.0.0 registry+https://registry.example/index";
    assert_eq!(state(named, &[other, two]), NOT_COMPARED);
    let unclear = "a = { version = 1 }";
    assert_eq!(state(unclear, &[&a, &b]), NOT_COMPARED);
}

/// Of a package it is not known whether it is a member. What it does not say
/// can be why the lockfile has an entry that no manifest accounts for, or
/// that entry is left over: then it is not read for the members either.
#[test]
fn an_entry_that_is_not_accounted_for_counts_beside_a_package_in_doubt() {
    let of = |x: &str, more: &[Package<'_>]| {
        let mut all: Vec<Package<'_>> = vec![("app 0.1.0", &["l"]), ("l 0.1.0", &[])];
        all.extend(more);
        let got = join(&[
            (
                "Cargo.toml",
                &app("[dependencies]\nl = { path = \"l\" }\n[workspace]")[..],
            ),
            ("Cargo.lock", &lock(&all)),
            (
                "l/Cargo.toml",
                "[package]\nname = \"l\"\nversion = \"0.1.0\"\n",
            ),
            // It can be the root of `x`.
            ("v/Cargo.toml", "[package\n"),
            (
                "v/x/Cargo.toml",
                &format!("[package]\nname = \"x\"\nversion = \"0.1.0\"\n{x}\n"),
            ),
        ]);
        got.state("Cargo.toml")
    };
    let unread = "[dependencies]\ngone = { path = \"../gone\" }";
    let gone: Package<'_> = ("gone 0.1.0", &[]);
    assert_eq!(of("", &[]), "read");
    assert_eq!(of("", &[gone]), STALE);
    assert_eq!(of(unread, &[]), "read");
    assert_eq!(of(unread, &[gone]), NOT_COMPARED);
}

/// Several of one crate are listed. Each that is not what one declaration
/// alone asks for has to be among those that another one can choose from, and
/// there are no more of them than such declarations.
#[test]
fn what_no_declaration_accounts_for_is_stale() {
    let all = ["a 1.2.0", "a 2.0.0", "a 3.0.0"].map(registry);
    let [one, two, three] = &all;
    let of = |more: &str| {
        let deps = format!("a = \"1\"\n{more}");
        state(&deps, &[one, two, three])
    };
    let named =
        |key: &str, range: &str| format!("{key} = {{ package = \"a\", version = \"{range}\" }}\n");
    // One of the two that are left.
    assert_eq!(of(&named("b", ">=1")), STALE);
    assert_eq!(of(&(named("b", ">=1") + &named("c", ">=2"))), NOT_COMPARED);
    // The last one is none that `c` could have.
    assert_eq!(of(&(named("b", "2") + &named("c", ">=1, <3"))), STALE);
    assert_eq!(of(&(named("b", "2") + &named("c", ">=1"))), NOT_COMPARED);
}

/// A package whose version is not the one that is locked has the entry of its
/// name only if there is one such entry and one such package.
#[test]
fn an_entry_with_another_version_needs_to_be_the_only_candidate() {
    let of = |versions: &[&str], locked: &[&str]| {
        let mut files = vec![(
            "Cargo.toml".to_string(),
            "[workspace]\nmembers = [\"m*\"]\n".to_string(),
        )];
        for (i, v) in versions.iter().enumerate() {
            let text = app("[dependencies]\nlib = { path = \"../lib\" }").replace("0.1.0", v);
            files.push((format!("m{i}/Cargo.toml"), text));
        }
        files.push((
            "lib/Cargo.toml".into(),
            "[package]\nname = \"lib\"\nversion = \"0.1.0\"\n".into(),
        ));
        let ids: Vec<String> = locked.iter().map(|v| format!("app {v}")).collect();
        let mut packages: Vec<Package<'_>> = vec![("lib 0.1.0", &[])];
        packages.extend(ids.iter().map(|id| (id.as_str(), &["lib"][..])));
        files.push(("Cargo.lock".into(), lock(&packages)));
        let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (&p[..], &t[..])).collect();
        join(&files).starts("m0/Cargo.toml")
    };
    assert_eq!(of(&["0.1.0"], &["0.3.0"]), ["app@0.3.0 Own"]);
    assert_eq!(of(&["0.1.0", "0.2.0"], &["0.3.0"]), [""; 0]);
    assert_eq!(of(&["0.1.0"], &["0.3.0", "0.4.0"]), [""; 0]);
    assert_eq!(of(&["0.3.0"], &["0.3.0", "0.4.0"]), ["app@0.3.0 Own"]);
}

/// The part of a version that has to stay for another one to take its place.
#[test]
fn a_class_of_versions_ends_at_the_first_part_that_is_not_zero() {
    for (version, class) in [
        ("1.2.3", "1"),
        ("10.0.0", "10"),
        ("0.1.5", "0.1"),
        ("0.0.3", "0.0.3"),
        ("0.0.0", "0.0.0"),
    ] {
        assert_eq!(compatible_class(version), class);
    }
}

/// With another version Cargo looks at a package anew, and chooses again
/// where a range has more than one version.
#[test]
fn a_package_with_a_new_version_can_choose_again() {
    let (one, two) = (registry("a 1.2.0"), registry("a 2.0.0"));
    let b = registry("b 1.0.0");
    let of = |version: &str, range: &str| {
        let text = lock(&[
            ("app 0.1.0", &["a 2.0.0", "b"]),
            (&one, &[]),
            (&two, &[]),
            (&b, &["a 1.2.0"]),
        ]);
        let manifest = app(&format!("[dependencies]\na = \"{range}\"\nb = \"1\""));
        pair(&manifest.replace("0.1.0", version), &text).state("Cargo.toml")
    };
    assert_eq!(of("0.1.0", ">=1"), AGREES);
    assert_eq!(of("0.1.1", ">=1"), STALE);
    assert_eq!(of("0.1.1", "2"), STALE);
}

/// Cargo refuses a lockfile with `--locked` if it has another version of a
/// package that it has to hold, and that for all who share it.
#[test]
fn a_package_has_to_be_locked_with_its_own_version() {
    let of = |app: &str, lib: &str, locked: &str| {
        let member = |name: &str, version: &str, rest: &str| {
            format!("[package]\nname = \"{name}\"\n{version}{rest}")
        };
        let needs = "[dependencies]\nlib = { path = \"../lib\" }\n";
        let manifests = [
            member("app", app, needs),
            member("lib", lib, ""),
            member("other", "version = \"0.1.0\"\n", needs),
        ];
        let text = lock(&[
            ("app 0.1.0", &["lib"]),
            (&format!("lib {locked}"), &[]),
            ("other 0.1.0", &["lib"]),
        ]);
        let got = join(&[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"app\", \"other\"]\nexclude = [\"lib\"]\n\
                 [workspace.package]\nversion = \"0.1.0\"\n",
            ),
            ("app/Cargo.toml", &manifests[0]),
            ("lib/Cargo.toml", &manifests[1]),
            ("other/Cargo.toml", &manifests[2]),
            ("Cargo.lock", &text),
        ]);
        ["app", "other"].map(|p| got.state(&format!("{p}/Cargo.toml")))
    };
    let (own, inherited) = ("version = \"0.1.0\"\n", "version.workspace = true\n");
    let moved = "version = \"0.1.1\"\n";
    let read = ["read", "read"];
    assert_eq!(of(own, own, "0.1.0"), read);
    assert_eq!(of(inherited, own, "0.1.0"), read);
    // One without a version has this one.
    assert_eq!(of(own, "", "0.0.0"), read);
    assert_eq!(of(moved, own, "0.1.0"), [STALE, STALE]);
    assert_eq!(of(own, moved, "0.1.0"), [STALE, STALE]);
    assert_eq!(of(own, own, "0.1.1"), [STALE, STALE]);
    assert_eq!(of(own, "", "0.1.0"), [NOT_COMPARED, NOT_COMPARED]);
}

#[test]
fn every_member_has_to_agree() {
    let of = |m: &str, n: &str| {
        let root = "[workspace]\nmembers = [\"m\", \"n\"]\n";
        let got = workspace(root, &[("m", "member", m), ("n", "n", n)]);
        ["m", "n"].map(|p| got.state(&format!("{p}/Cargo.toml")))
    };
    // The other one has no entry, and Cargo would add one.
    assert_eq!(of(NEEDS_A, ""), [STALE, "read"]);
    assert_eq!(of(NEEDS_A, NEEDS_A), [STALE, NO_ENTRY]);
    assert_eq!(
        of(NEEDS_A, "[dependencies]\na = 7"),
        [NOT_COMPARED, "partial manifest_not_read"]
    );
    // A package that the lockfile has and nobody accounts for.
    let a = registry("a 1.2.0");
    let text = lock(&[("app 0.1.0", &["a"]), (&a, &[]), ("gone 0.1.0", &[])]);
    assert_eq!(pair(&app(NEEDS_A), &text).state("Cargo.toml"), STALE);
}

// --------------------------------- what the lockfile does not say: features

/// `a` was locked without its default features, which are on now. Nothing in
/// the lockfile tells, whatever it holds.
#[test]
fn a_crate_from_elsewhere_can_have_other_features_than_were_locked() {
    let a = registry("a 1.2.0");
    let git = "a 1.2.0 git+https://host.example/o/a#0123";
    for (spec, locked) in [
        ("\"1\"", &a[..]),
        ("{ version = \"1\", default-features = false }", &a),
        ("{ version = \"1\", features = [\"x\"] }", &a),
        ("{ git = \"https://host.example/o/a\" }", git),
    ] {
        assert_eq!(state(&format!("a = {spec}"), &[locked]), AGREES, "{spec}");
    }
    // What is there is still said.
    let text = lock(&[("app 0.1.0", &["a"]), (&a, &[])]);
    let got = pair(&app(NEEDS_A), &text);
    assert_eq!(got.starts("Cargo.toml"), ["app@0.1.0 Own"]);
    // Every other reason comes first.
    assert_eq!(state("a = \"2\"", &[&a]), STALE);
    let corp = "a 1.2.0 registry+https://corp.example/index";
    let named = "a = { version = \"1\", registry = \"x\" }";
    assert_eq!(state(named, &[corp]), NOT_COMPARED);
    let broken = format!("{}[dev-dependencies]\nb = 7", app(NEEDS_A));
    assert_eq!(
        pair(&broken, &text).state("Cargo.toml"),
        "partial manifest_not_read"
    );
}

/// It counts for whoever reaches such a crate through packages of the
/// repository, and for no one else.
#[test]
fn only_who_reaches_a_crate_from_elsewhere_can_lack_its_features() {
    let a = registry("a 1.2.0");
    let path = |name: &str| format!("[dependencies]\n{name} = {{ path = \"../{name}\" }}\n");
    let packages = [
        ("one", path("two")),
        (
            "two",
            path("three") + "[dev-dependencies]\none = { path = \"../one\" }\n",
        ),
        ("three", NEEDS_A.to_string()),
        ("alone", path("empty")),
        ("empty", String::new()),
    ];
    let mut files = vec![
        (
            "Cargo.toml".to_string(),
            "[workspace]\nmembers = [\"*\"]\n".to_string(),
        ),
        (
            "Cargo.lock".into(),
            lock(&[
                (&a, &[]),
                ("alone 0.1.0", &["empty"]),
                ("empty 0.1.0", &[]),
                ("one 0.1.0", &["two"]),
                ("three 0.1.0", &["a"]),
                ("two 0.1.0", &["one", "three"]),
            ]),
        ),
    ];
    for (name, rest) in &packages {
        let text = app(rest).replace("\"app\"", &format!("\"{name}\""));
        files.push((format!("{name}/Cargo.toml"), text));
    }
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (&p[..], &t[..])).collect();
    let got = join(&files);
    let states =
        ["one", "two", "three", "alone", "empty"].map(|p| got.state(&format!("{p}/Cargo.toml")));
    assert_eq!(states, [AGREES, AGREES, AGREES, "read", "read"]);
}

/// A crate from elsewhere can turn on features of a package that a patch puts
/// in its way. Then more is locked for all who use that package.
#[test]
fn a_patch_can_have_features_turned_on_from_elsewhere() {
    let a = registry("a 1.2.0");
    let of = |fork: &str| {
        let text = lock(&[
            (&a, &[]),
            ("b 1.1.0", &[]),
            ("m 0.1.0", &["b"]),
            ("n 0.1.0", &["a"]),
        ]);
        let package = |name: &str, needs: &str| {
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n[dependencies]\n{needs}\n")
        };
        let ws = "[workspace]\nmembers = [\"m\", \"n\"]\n\
                  [patch.crates-io]\nb = { path = \"../fork\" }\n";
        let got = join(&[
            ("w/Cargo.toml", ws),
            ("w/Cargo.lock", &text),
            (
                "w/m/Cargo.toml",
                &package("m", "b = { path = \"../../fork\" }"),
            ),
            ("w/n/Cargo.toml", &package("n", "a = \"1\"")),
            ("fork/Cargo.toml", fork),
        ]);
        got.state("w/m/Cargo.toml")
    };
    assert_eq!(of(FORK), "read");
    let choice = "[dependencies]\nc = { version = \"1\", optional = true }";
    assert_eq!(of(&format!("{FORK}{choice}")), AGREES);
}

/// Such a feature can also turn one on in a package that the patched one needs,
/// however far that is from it. More is locked then for a member that needs only
/// that package. Seen with Cargo 1.100: `r/up` turns on `p/extra`, and that
/// `q/more`, which brings in `z`.
#[test]
fn a_feature_reaches_through_a_patch_into_what_it_needs() {
    let r = registry("r 1.0.0");
    // The lockfile is from before `n` asked for `up`.
    let of = |p: &str, q: &str| {
        let text = lock(&[
            ("m 0.1.0", &["q"]),
            ("n 0.1.0", &["r"]),
            ("o 0.1.0", &["s"]),
            ("q 0.1.0", &["s"]),
            (&r, &[]),
            ("s 0.1.0", &[]),
        ]) + "\n[[patch.unused]]\nname = \"p\"\nversion = \"0.1.0\"\n";
        let ws = "[workspace]\nmembers = [\"m\", \"n\", \"o\"]\n\
                  [patch.crates-io]\np = { path = \"../p\" }\n";
        let package = |name: &str, needs: &str| {
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n{needs}\n")
        };
        let q_needs = "[dependencies]\ns = { path = \"../s\" }\n\
                       z = { path = \"../z\", optional = true }\n";
        let got = join(&[
            ("w/Cargo.toml", ws),
            ("w/Cargo.lock", &text),
            (
                "w/m/Cargo.toml",
                &package("m", "[dependencies]\nq = { path = \"../../q\" }"),
            ),
            (
                "w/n/Cargo.toml",
                &package(
                    "n",
                    "[dependencies]\nr = { version = \"1\", features = [\"up\"] }",
                ),
            ),
            (
                "w/o/Cargo.toml",
                &package("o", "[dependencies]\ns = { path = \"../../s\" }"),
            ),
            (
                "p/Cargo.toml",
                &package(
                    "p",
                    &format!("[dependencies]\nq = {{ path = \"../q\" }}\n{p}"),
                ),
            ),
            ("q/Cargo.toml", &package("q", &format!("{q_needs}{q}"))),
            ("s/Cargo.toml", &package("s", "")),
            ("z/Cargo.toml", &package("z", "")),
        ]);
        ["m", "o"].map(|m| got.state(&format!("w/{m}/Cargo.toml")))
    };
    for (p, q) in [
        ("extra = [\"q/more\"]", "more = [\"dep:z\"]"),
        ("extra = [\"q/more\"]", "more = [\"z\"]"),
        ("extra = [\"q/z\"]", ""),
        ("extra = [\"on\"]\non = [\"q/more\"]", "more = [\"dep:z\"]"),
    ] {
        let features = |of: &str| format!("[features]\n{of}\n");
        // `o` does not need `q`, and `s` has nothing to turn on.
        assert_eq!(of(&features(p), &features(q)), [AGREES, "read"], "{p} {q}");
    }
}

/// A feature that a crate from elsewhere turns on can bring in a package of the
/// repository that nothing else here leads to. Cargo takes such a lockfile.
#[test]
fn a_package_that_only_such_a_feature_brings_in_is_not_stale() {
    let r = registry("r 1.0.0");
    let of = |patch: &str, optional: &str| {
        let text = lock(&[
            ("app 0.1.0", &["r"]),
            ("p 0.1.0", &["z"]),
            (&r, &["p"]),
            ("z 0.1.0", &[]),
        ]);
        let root = format!("[dependencies]\nr = \"1\"\n[patch.crates-io]\n{patch}");
        let p = format!(
            "[package]\nname = \"p\"\nversion = \"0.1.0\"\n\
             [dependencies]\nz = {{ path = \"../z\"{optional} }}\n"
        );
        join(&[
            ("Cargo.toml", &app(&root)),
            ("Cargo.lock", &text),
            ("p/Cargo.toml", &p),
            (
                "z/Cargo.toml",
                "[package]\nname = \"z\"\nversion = \"0.1.0\"\n",
            ),
        ])
        .state("Cargo.toml")
    };
    let patch = "p = { path = \"p\" }\n";
    assert_eq!(of(patch, ""), AGREES);
    assert_eq!(of(patch, ", optional = true"), NOT_COMPARED);
    assert_eq!(of("", ""), STALE);
}

/// What a package in doubt asks for is not sure either. If it is no member,
/// Cargo drops what only its features brought in.
#[test]
fn a_feature_that_a_package_in_doubt_asks_for_is_not_taken_for_sure() {
    let text = lock(&[("m 0.1.0", &["q"]), ("q 0.1.0", &["z"]), ("z 0.1.0", &[])]);
    let package = |name: &str, needs: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n[dependencies]\n{needs}\n")
    };
    let of = |q: &str| {
        join(&[
            ("w/Cargo.toml", "[workspace]\nmembers = [\"m\"]\n"),
            ("w/Cargo.lock", &text),
            (
                "w/m/Cargo.toml",
                &package("m", "q = { path = \"../../q\" }"),
            ),
            // What a backslash stands for depends on the system.
            (
                "w/in/Cargo.toml",
                "[workspace]\nexclude = [\"u\", 'x\\y']\n",
            ),
            (
                "w/in/u/Cargo.toml",
                &package("u", "q = { path = \"../../../q\", features = [\"more\"] }"),
            ),
            ("q/Cargo.toml", &package("q", q)),
            ("z/Cargo.toml", &package("z", "")),
        ])
        .state("w/m/Cargo.toml")
    };
    let z = "z = { path = \"../z\"";
    let q = |optional: &str, more: &str| format!("{z}{optional} }}\n[features]\nmore = [{more}]");
    assert_eq!(of(&q(", optional = true", "\"dep:z\"")), AGREES);
    assert_eq!(of(&q("", "")), "read");
}

/// What a crate from elsewhere turns on in a patch is listed there, and no
/// manifest of the repository asks for it. The same for what the patch turns on
/// in another package here. Cargo takes such a lockfile.
#[test]
fn features_turned_on_from_elsewhere_do_not_make_a_patch_stale() {
    let of = |user: &str, p_needs: &[&str], q_needs: &[&str]| {
        let root = app(&format!(
            "[dependencies]\n{user} = \"1\"\n[patch.crates-io]\np = {{ path = \"p\" }}\n"
        ));
        let (a, b, x) = (
            registry("a 1.2.0"),
            registry("b 1.0.0"),
            registry("x 1.0.0"),
        );
        let app_needs = [user];
        let mut locked: Vec<Package<'_>> = vec![(&a, &[]), ("app 0.1.0", &app_needs), (&b, &[])];
        locked.extend([("p 1.0.0", p_needs), ("q 1.0.0", q_needs)]);
        if user == "x" {
            locked.push((&x, &["p"]));
        }
        join(&[
            ("Cargo.toml", &root),
            (
                "p/Cargo.toml",
                "[package]\nname = \"p\"\nversion = \"1.0.0\"\n[features]\nmore = [\"dep:a\", \"q/more\"]\n\
                 [dependencies]\na = { version = \"1\", optional = true }\nq = { path = \"../q\" }\n",
            ),
            (
                "q/Cargo.toml",
                "[package]\nname = \"q\"\nversion = \"1.0.0\"\n[features]\nmore = [\"dep:b\"]\n\
                 [dependencies]\nb = { version = \"1\", optional = true }\n",
            ),
            ("Cargo.lock", &lock(&locked)),
        ])
        .state("Cargo.toml")
    };
    assert_eq!(of("x", &["a", "q"], &["b"]), NOT_COMPARED);
    assert_eq!(of("x", &["q"], &["b"]), NOT_COMPARED);
    // Here all that asks for it now is in the repository. But the lockfile does
    // not say whether that is still so once it is brought up to date.
    assert_eq!(of("p", &["a", "q"], &[]), NOT_COMPARED);
    assert_eq!(of("p", &["q"], &["b"]), NOT_COMPARED);
}

// ---------------------------------------------------------------- patches

const FORK: &str = "[package]\nname = \"b\"\nversion = \"1.1.0\"\n";

/// The state of `app`, which needs `a`, which needs `b`. The manifest has
/// this patch, the lockfile this `b`, and what follows.
fn patched(patch: &str, b: &str, b_needs: &[&str], fork: &str, more: &str) -> String {
    let (a, c) = (registry("a 1.2.0"), registry("c 1.0.0"));
    let mut packages: Vec<Package<'_>> = vec![("app 0.1.0", &["a"]), (&a, &["b"]), (b, b_needs)];
    if !b_needs.is_empty() {
        packages.push((&c, &[]));
    }
    let manifest = app(&format!("[dependencies]\na = \"1\"\n{patch}"));
    join(&[
        ("Cargo.toml", &manifest),
        ("Cargo.lock", &(lock(&packages) + more)),
        ("fork/Cargo.toml", fork),
    ])
    .state("Cargo.toml")
}

#[test]
fn a_patch_has_to_be_in_the_lockfile() {
    let published = registry("b 1.1.0");
    let path = "[patch.crates-io]\nb = { path = \"fork\" }";
    let of = |patch: &str, b: &str| patched(patch, b, &[], FORK, "");
    assert_eq!(of("", &published), AGREES);
    assert_eq!(of(path, "b 1.1.0"), AGREES);
    // It was added, and it was taken away.
    assert_eq!(of(path, &published), STALE);
    assert_eq!(of("", "b 1.1.0"), STALE);
    // One that nothing uses is listed.
    let unused = "\n[[patch.unused]]\nname = \"b\"\nversion = \"1.1.0\"\n";
    assert_eq!(patched(path, &published, &[], FORK, unused), AGREES);
    let other = unused.replace("1.1.0", "1.0.0");
    assert_eq!(patched(path, &published, &[], FORK, &other), STALE);
    // The version of the folder, its name and what it needs count.
    let moved = FORK.replace("1.1.0", "1.2.0");
    assert_eq!(patched(path, "b 1.1.0", &[], &moved, ""), NOT_COMPARED);
    let renamed = FORK.replace("\"b\"", "\"c\"");
    assert_eq!(patched(path, "b 1.1.0", &[], &renamed, ""), STALE);
    let needs = format!("{FORK}[dependencies]\nc = \"1\"");
    assert_eq!(patched(path, "b 1.1.0", &[], &needs, ""), STALE);
    assert_eq!(patched(path, "b 1.1.0", &["c"], &needs, ""), AGREES);
    assert_eq!(patched(path, "b 1.1.0", &["c"], FORK, ""), STALE);
    // Which features `a` asks for is not known.
    let choice = format!("{FORK}[dependencies]\nc = {{ version = \"1\", optional = true }}");
    assert_eq!(patched(path, "b 1.1.0", &[], &choice, ""), NOT_COMPARED);
    // Its default ones are asked for unless `a` says otherwise.
    let default = format!("{choice}\n[features]\ndefault = [\"c\"]");
    assert_eq!(patched(path, "b 1.1.0", &["c"], &default, ""), NOT_COMPARED);
    // Of one that is not used that says nothing.
    assert_eq!(patched(path, &published, &[], &needs, unused), AGREES);

    let git = "[patch.crates-io]\nb = { git = \"https://host.example/b\", branch = \"x\" }";
    let locked = "b 1.1.0 git+https://host.example/b?branch=x#0123";
    assert_eq!(of(git, locked), AGREES);
    assert_eq!(of("", locked), STALE);
    assert_eq!(of(git, "b 1.1.0 git+https://host.example/b#0123"), STALE);
    assert_eq!(of(git, &published), STALE);
    let source = "source = \"git+https://host.example/b?branch=x#0123\"\n";
    let listed = format!("{unused}{source}");
    assert_eq!(patched(git, &published, &[], FORK, &listed), AGREES);
    assert_eq!(patched(git, &published, &[], FORK, unused), STALE);
    let range = git.replace("branch", "version = \"2\", branch");
    assert_eq!(of(&range, locked), STALE);

    for not_compared in [
        "[patch.mine]\nb = { path = \"fork\" }",
        "[patch.crates-io]\nb = { path = \"gone\" }",
        "[patch.crates-io]\nb = \"1.1\"",
        "[patch.crates-io]\nb = { path = 7 }",
        "[patch.crates-io]\nb = { path = \"fork\", branch = 7 }",
        "[patch]\ncrates-io = 7",
        "patch = 7",
    ] {
        assert!(!agrees(&of(not_compared, "b 1.1.0")), "{not_compared}");
        assert!(!agrees(&of(not_compared, &published)), "{not_compared}");
    }
}

/// The folder is in the lockfile because the package itself asks for it. That
/// it is also the patch of a crate can be new.
#[test]
fn a_patch_beside_a_version_it_could_replace_is_not_compared() {
    let of = |published: &str| {
        let (a, b) = (registry("a 1.2.0"), registry(published));
        let manifest = app("[dependencies]\na = \"1\"\nb = { path = \"fork\" }\n\
             [patch.crates-io]\nb = { path = \"fork\" }");
        let text = lock(&[
            ("app 0.1.0", &["a", "b 1.1.0"]),
            (&a, &[published]),
            ("b 1.1.0", &[]),
            (&b, &[]),
        ]);
        let files = [
            ("Cargo.toml", &manifest[..]),
            ("Cargo.lock", &text),
            ("fork/Cargo.toml", FORK),
        ];
        join(&files).state("Cargo.toml")
    };
    assert_eq!(of("b 1.0.0"), NOT_COMPARED);
    assert_eq!(of("b 2.0.0"), AGREES);
    assert_eq!(of("b 0.1.0"), AGREES);
}

#[test]
fn a_patch_whose_folder_has_another_name_is_stale() {
    let manifest =
        app("[dependencies]\nc = { path = \"fork\" }\n[patch.crates-io]\nb = { path = \"fork\" }");
    let files = [
        ("Cargo.toml", &manifest[..]),
        (
            "Cargo.lock",
            &lock(&[("app 0.1.0", &["c"]), ("c 1.1.0", &[])]),
        ),
        ("fork/Cargo.toml", &FORK.replace("\"b\"", "\"c\"")),
    ];
    assert_eq!(join(&files).state("Cargo.toml"), STALE);
}

/// A repository can depend on another one, or have been led there by a patch
/// that is gone.
#[test]
fn a_repository_that_leads_to_another_one_is_not_compared() {
    let of = |b: &str, patch: &str| {
        let a = "a 1.0.0 git+https://host.example/a#0123";
        let text = lock(&[("app 0.1.0", &["a"]), (a, &["b"]), (b, &[])]);
        let git = "a = { git = \"https://host.example/a\" }";
        pair(&app(&format!("[dependencies]\n{git}\n{patch}")), &text).state("Cargo.toml")
    };
    let other = "b 1.0.0 git+https://host.example/b#0123";
    assert_eq!(of(other, ""), NOT_COMPARED);
    assert_eq!(of("b 1.0.0 git+https://host.example/a#0123", ""), AGREES);
    assert_eq!(of(&registry("b 1.0.0"), ""), AGREES);
    let patch = "[patch.\"https://host.example/x\"]\nb = { git = \"https://host.example/b\" }";
    assert_eq!(of(other, patch), AGREES);
}

/// Cargo reads its configuration in the folder of the lockfile and in those
/// above it.
#[test]
fn a_patch_in_the_configuration_is_not_compared() {
    let a = registry("a 1.2.0");
    let text = lock(&[("app 0.1.0", &["a"]), (&a, &[])]);
    let manifest = app(NEEDS_A);
    let of = |path: &str, config: &str| {
        let files = [
            ("p/Cargo.toml", &manifest[..]),
            ("p/Cargo.lock", &text),
            (path, config),
        ];
        let got = join(&files);
        assert!(got.0.diagnostics.is_empty());
        got.state("p/Cargo.toml")
    };
    let patch = "[patch.crates-io]\na = { path = \"a\" }";
    for path in [
        ".cargo/config.toml",
        ".cargo/config",
        "p/.cargo/config.toml",
    ] {
        assert_eq!(of(path, patch), NOT_COMPARED, "{path}");
        assert_eq!(of(path, "[patch"), NOT_COMPARED, "{path}");
        // Another file, which can have a patch, and another lockfile. Cargo
        // 1.100 goes by both.
        let more = "include = [\"more.toml\"]";
        assert_eq!(of(path, more), NOT_COMPARED, "{path}");
        let moved = "[resolver]\nlockfile-path = \"x/Cargo.lock\"";
        assert_eq!(of(path, moved), NOT_COMPARED, "{path}");
        let other = "[resolver]\nincompatible-rust-versions = \"allow\"";
        assert_eq!(of(path, other), AGREES, "{path}");
        assert_eq!(of(path, "[build]\njobs = 1"), AGREES, "{path}");
        // These take the place of crates. Cargo 1.100 fails if it is no list of
        // texts, and if a folder is not there.
        for paths in ["[paths]", "paths = \"x\"", "paths = [1]", "paths = [\"x\"]"] {
            assert_eq!(of(path, paths), NOT_COMPARED, "{path} {paths}");
        }
        assert_eq!(of(path, "paths = []"), AGREES, "{path}");
    }
    assert_eq!(of("p/x/.cargo/config.toml", patch), AGREES);
    assert_eq!(of("q/.cargo/config.toml", patch), AGREES);
    assert_eq!(of("p/config.toml", patch), AGREES);
}

/// Cargo passes over a file that a configuration includes with `optional` and
/// that is not there. Each was tried with Cargo 1.100.
#[test]
fn an_optional_include_of_a_file_that_is_not_there_decides_on_nothing() {
    let a = registry("a 1.2.0");
    let text = lock(&[("app 0.1.0", &["a"]), (&a, &[])]);
    let manifest = app(NEEDS_A);
    let of = |config: &str, other: &str| {
        join(&[
            ("p/Cargo.toml", &manifest[..]),
            ("p/Cargo.lock", &text),
            ("p/.cargo/config.toml", config),
            (other, "[patch.crates-io]\na = { path = \"a\" }"),
        ])
        .state("p/Cargo.toml")
    };
    let one = |path: &str| format!("include = [{{ path = \"{path}\", optional = true }}]");
    for path in [
        "gone.toml",
        "../gone.toml",
        "./x//gone.toml",
        "../../gone.toml",
    ] {
        assert_eq!(of(&one(path), "p/other.toml"), AGREES, "{path}");
    }
    assert_eq!(of("include = []", "p/other.toml"), AGREES);
    let long = "[[include]]\npath = \"gone.toml\"\noptional = true";
    assert_eq!(of(long, "p/other.toml"), AGREES);
    // It is there, also under a name that only some file systems take for it.
    for (path, there) in [
        ("more.toml", "p/.cargo/more.toml"),
        ("more.toml", "p/.cargo/More.TOML"),
        ("../more.toml", "p/more.toml"),
        ("../../x/../more.toml", "more.toml"),
        ("../Cargo.toml", "p/other.toml"),
    ] {
        assert_eq!(of(&one(path), there), NOT_COMPARED, "{path}");
    }
    // It lies outside the repository, or Cargo refuses it.
    for path in [
        "../../../x.toml",
        "/x.toml",
        "x.txt",
        "",
        "{x}.toml",
        " x.toml",
        ".toml",
        "x/.toml",
        "x.TOML",
    ] {
        assert_eq!(of(&one(path), "p/other.toml"), NOT_COMPARED, "{path:?}");
    }
    assert_eq!(of(&one(".x.toml"), "p/other.toml"), AGREES);
    // Cargo cannot read a folder, and one that is there is not passed over.
    for (path, there) in [
        ("x.toml", "p/.cargo/x.toml/a"),
        ("x.toml", "p/.cargo/X.toml/a/b"),
        ("../../x.toml", "x.toml/a.toml/b"),
        ("../x.toml/y.toml", "p/x.toml/y.toml/a"),
    ] {
        assert_eq!(of(&one(path), there), NOT_COMPARED, "{path} {there}");
    }
    for there in ["p/.cargo/x.toml.d/a", "p/x.toml/a", ".cargo/x.toml/a"] {
        assert_eq!(of(&one("x.toml"), there), AGREES, "{there}");
    }
    assert_eq!(of(&one("../y/x.toml"), "p/y/z"), AGREES);
    // `p` and `.cargo` are on the way too.
    let deep = |n: usize| one(&("x/".repeat(n) + "x.toml"));
    assert_eq!(of(&deep(62), "p/other.toml"), AGREES);
    assert_eq!(of(&deep(63), "p/other.toml"), NOT_COMPARED);
    let long = "x".repeat(4096) + ".toml";
    assert_eq!(of(&one(&long), "p/other.toml"), NOT_COMPARED);
    for config in [
        "include = [\"gone.toml\"]",
        "include = \"gone.toml\"",
        "include = { path = \"gone.toml\", optional = true }",
        "include = [{ path = \"gone.toml\" }]",
        "include = [{ path = \"gone.toml\", optional = false }]",
        "include = [{ path = \"gone.toml\", optional = \"true\" }]",
        "include = [{ path = \"a.toml\", optional = true }, \"b.toml\"]",
        "include = [{ path = \"a.toml\", optional = true }]\n[patch.crates-io]",
    ] {
        assert_eq!(of(config, "p/other.toml"), NOT_COMPARED, "{config}");
    }
}

/// Nor can Cargo read a folder that has the name of its configuration. Tried
/// with Cargo 1.100.
#[test]
fn a_folder_in_the_place_of_the_configuration_is_not_compared() {
    let a = registry("a 1.2.0");
    let text = lock(&[("app 0.1.0", &["a"]), (&a, &[])]);
    let manifest = app(NEEDS_A);
    let of = |there: &str| {
        let files = [
            ("p/Cargo.toml", &manifest[..]),
            ("p/Cargo.lock", &text),
            (there, ""),
        ];
        join(&files).state("p/Cargo.toml")
    };
    for there in [
        "p/.cargo/config.toml/a",
        "p/.cargo/config/a/b",
        ".cargo/config.toml/a",
    ] {
        assert_eq!(of(there), NOT_COMPARED, "{there}");
    }
    for there in ["q/.cargo/config.toml/a", "p/.cargo/a", "p/config.toml/a"] {
        assert_eq!(of(there), AGREES, "{there}");
    }
}

/// What lies behind a link or in a submodule is not known.
#[test]
fn an_optional_include_can_be_behind_a_link_or_in_a_submodule() {
    let a = registry("a 1.2.0");
    let text = lock(&[("app 0.1.0", &["a"]), (&a, &[])]);
    let manifest = app(NEEDS_A);
    let config = "include = [{ path = \"../conf/more.toml\", optional = true }]";
    let file = |path: &str, text: &str| crate::SourceFile {
        path: path.into(),
        blob_oid: path.into(),
        kind: crate::parser::FileKind::Manifest,
        bytes: text.into(),
    };
    let files = [
        file(".cargo/config.toml", config),
        file("Cargo.lock", &text),
        file("Cargo.toml", &manifest),
    ];
    let of = |link: &str, submodule: &str, unread: &str| {
        let out = crate::EcosystemParser::parse(
            &crate::gomod_cargo::GoCargoParser,
            &crate::ParseInput {
                snapshot: &crate::SnapshotId {
                    repo_id: "acme/app".into(),
                    ref_name: "refs/heads/main".into(),
                    commit: "c1".into(),
                },
                files: &files,
                unread: &[unread.to_string()],
                gitlinks: &[crate::parser::Gitlink {
                    path: submodule.into(),
                    is_text: true,
                    commit: "c2".into(),
                }],
                symlinks: &[link.to_string()],
                superproject_url: "https://example.test/x.git",
                limits: &crate::Limits::DEFAULT,
            },
        );
        out.locks[0].modules[0].state
    };
    let agrees = StartsState::Partial(StartsReason::FeaturesNotRecorded);
    let doubt = StartsState::Partial(StartsReason::DeclarationNotCompared);
    assert_eq!(of("x", "y", "z.toml"), agrees);
    assert_eq!(of("conf", "y", "z.toml"), doubt);
    assert_eq!(of("conf/more.toml", "y", "z.toml"), doubt);
    assert_eq!(of("x", "conf", "z.toml"), doubt);
    // Some file systems take these for the same.
    assert_eq!(of("x", "Conf", "z.toml"), doubt);
    assert_eq!(of("CONF", "y", "z.toml"), doubt);
    assert_eq!(of("x", "Conf/More.toml", "z.toml"), doubt);
    assert_eq!(of("x", "y", "conf/more.toml"), doubt);
}

/// The files that a configuration can include are noted, and only beside one.
#[test]
fn what_a_configuration_can_include_is_noted() {
    let found = |paths: &[&str]| {
        let entries: Vec<lanternfish_core::TreeEntry> = paths
            .iter()
            .map(|path| lanternfish_core::TreeEntry {
                mode: lanternfish_core::EntryMode::Regular,
                oid: "0".into(),
                size: Some(1),
                // `?` stands for a byte that is no text.
                path: path
                    .bytes()
                    .map(|b| if b == b'?' { 255 } else { b })
                    .collect(),
            })
            .collect();
        crate::parser::unread_manifests(crate::ParserGroup::GoCargo, &entries, ["Cargo.toml"])
    };
    assert!(found(&["Cargo.toml", "a.toml", "b/c.TOML", "toml"]).is_empty());
    let beside = [
        ".cargo/config.toml",
        "Cargo.toml",
        "a.toml",
        "b/c.TOML",
        "toml",
    ];
    assert_eq!(found(&beside), [".cargo/config.toml", "a.toml", "b/c.TOML"]);
    // Of folders the first one on the way, once.
    let folders = [
        ".cargo/config.toml",
        "Cargo.toml",
        "a/x.toml/b",
        "a/x.toml/y.toml/c",
        "a/x.toml/z.toml",
    ];
    assert_eq!(
        found(&folders),
        [".cargo/config.toml", "a/x.toml/z.toml", "a/x.toml"]
    );
    // One in the place of a configuration counts by itself.
    let config = ["Cargo.toml", "x.toml/a", "p/.cargo/config/.cargo/config/a"];
    assert_eq!(found(&config), ["p/.cargo/config"]);
    let no_text = [".cargo/config.toml", "Cargo.toml", "x.toml/?"];
    assert_eq!(found(&no_text), [".cargo/config.toml", "x.toml"]);
}

/// Cargo locks a member with all its features, so nothing that a patch leads to
/// can turn on more of them.
#[test]
fn the_choices_of_a_member_are_not_open_beside_a_patch() {
    // Where `n` and `o` are: members, or beside the workspace.
    let of = |at: &str| {
        let text = lock(&[("m 0.1.0", &["n"]), ("n 0.1.0", &["o"]), ("o 0.1.0", &[])])
            + "\n[[patch.unused]]\nname = \"b\"\nversion = \"1.1.0\"\n";
        let ws = "[workspace]\nmembers = [\"*\"]\n\
                  [patch.crates-io]\nb = { path = \"../fork\" }\n";
        let package = |name: &str, needs: &str| {
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n[dependencies]\n{needs}\n")
        };
        let needs = format!("n = {{ path = \"../../{at}n\", features = [\"o\"] }}");
        join(&[
            ("w/Cargo.toml", ws),
            ("w/Cargo.lock", &text),
            ("w/m/Cargo.toml", &package("m", &needs)),
            (
                &format!("{at}n/Cargo.toml"),
                &package("n", "o = { path = \"../o\", optional = true }"),
            ),
            (&format!("{at}o/Cargo.toml"), &package("o", "")),
            ("fork/Cargo.toml", FORK),
        ])
        .state("w/m/Cargo.toml")
    };
    assert_eq!(of("w/"), "read");
    assert_eq!(of(""), AGREES);
}

// ------------------------------------------------- members and their steps

/// A glob can name a folder whose manifest is not one: it was not read, or it
/// has no package.
#[test]
fn a_glob_that_names_a_folder_without_a_package_leaves_the_members_open() {
    let with = |fields: &str, path: &str, text: &str| {
        let a = registry("a 1.2.0");
        let lock = lock(&[(&a, &[]), ("m 0.1.0", &["a"])]);
        let ws = format!("[workspace]\nmembers = [\"*\"]\n{fields}");
        let m = format!("[package]\nname = \"m\"\nversion = \"0.1.0\"\n{NEEDS_A}\n");
        let files = [
            ("w/Cargo.toml", &ws[..]),
            ("w/Cargo.lock", &lock),
            ("w/m/Cargo.toml", &m),
            (path, text),
        ];
        join(&files).state("w/m/Cargo.toml")
    };
    let of = |path: &str, text: &str| with("", path, text);
    for text in ["[package\n", "[profile.release]\n"] {
        // Cargo passes over one that is left out.
        assert_eq!(with("exclude = [\"z\"]", "w/z/Cargo.toml", text), AGREES);
        // The first and the last of the folders below the workspace.
        assert_eq!(of("w/a/Cargo.toml", text), NOT_COMPARED, "{text}");
        assert_eq!(of("w/z/Cargo.toml", text), NOT_COMPARED, "{text}");
        assert_eq!(of("w/z/z/Cargo.toml", text), AGREES, "{text}");
        // Beside it, before and after.
        assert_eq!(of("a/Cargo.toml", text), AGREES, "{text}");
        assert_eq!(of("xyz/Cargo.toml", text), AGREES, "{text}");
        assert_eq!(of("w-z/Cargo.toml", text), AGREES, "{text}");
    }
}

#[test]
fn each_inherited_name_takes_a_step() {
    let of = |names: usize| {
        let uses: String = (0..names)
            .map(|i| format!("a{i}.workspace = true\n"))
            .collect();
        let stated: String = (0..names).map(|i| format!("a{i} = \"1\"\n")).collect();
        let root = "[workspace]\nmembers = [\"m\"]\n[workspace.dependencies]\n".to_string();
        let m = format!("[package]\nname = \"m\"\nversion = \"0.1.0\"\n[dependencies]\n{uses}");
        // The lockfiles of other workspaces that lead to it.
        let files = [
            ("Cargo.toml".to_string(), root + &stated),
            ("m/Cargo.toml".into(), m),
            ("Cargo.lock".into(), lock(&[("m 0.1.0", &[])])),
        ];
        steps(&files)
    };
    // One to look for a path, one to read it, and what it takes to compare.
    let one = 1 + 1 + 24;
    assert_eq!(of(101) - of(100), one);
    assert_eq!(of(400) - of(100), 300 * one);
}

/// The same for the members of a workspace, by their names and by a glob.
#[test]
fn each_member_takes_its_steps() {
    let of = |members: &str, n: usize| {
        let packages = (0..n).map(|i| {
            let text = format!("[package]\nname = \"p{i:03}\"\nversion = \"0.1.0\"\n");
            (format!("m/p{i:03}/Cargo.toml"), text)
        });
        let names: String = (0..n).map(|i| format!("\"m/p{i:03}\", ")).collect();
        let members = members.replace("NAMES", &names);
        let mut files = vec![
            (
                "Cargo.toml".to_string(),
                format!("[workspace]\nmembers = [{members}]\n"),
            ),
            ("Cargo.lock".into(), lock(&[])),
        ];
        files.extend(packages);
        steps(&files)
    };
    // The folder above, the member itself, and what it takes to compare it.
    let each = 1 + 1 + 24;
    // Its name in the list.
    assert_eq!(of("NAMES", 60) - of("NAMES", 50), 10 * (each + 1));
    // The glob, its two parts, and the letters of the second.
    let glob = of("\"m/*\"", 60) - of("\"m/*\"", 50);
    assert_eq!(glob, 10 * (each + 3 + 5));
}

/// Whatever the number of steps there are, a stale lockfile is never read,
/// and one that agrees is read once they are enough.
#[test]
fn too_few_steps_never_make_a_lockfile_read() {
    let a = registry("a 1.2.0");
    let text = lock(&[
        ("app 0.1.0", &["a", "dev", "lib"]),
        (&a, &[]),
        ("dev 0.1.0", &["a"]),
        ("lib 0.1.0", &["a"]),
    ]);
    let package = |name: &str| format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n");
    let needs = "[dependencies]\na.workspace = true\n";
    let ws = "[workspace]\nmembers = [\"m/*\", \"m/dev\"]\nexclude = [\"lib\"]\n\
              [workspace.dependencies]\na = \"1\"\nlib = { path = \"lib\" }\n";
    let app = format!(
        "{}{needs}lib.workspace = true\n[dev-dependencies]\ndev = {{ path = \"../dev\" }}\n",
        package("app")
    );
    let files = |stale: &str| {
        let more = |of: &str| {
            if of == stale {
                "[build-dependencies]\nb = \"1\"\n"
            } else {
                ""
            }
        };
        vec![
            ("Cargo.toml".to_string(), ws.to_string()),
            ("Cargo.lock".into(), text.clone()),
            ("m/app/Cargo.toml".into(), app.clone() + more("app")),
            (
                "m/dev/Cargo.toml".into(),
                package("dev") + needs + more("dev"),
            ),
            (
                "lib/Cargo.toml".into(),
                package("lib") + "[dependencies]\na = \"1\"\n" + more("lib"),
            ),
        ]
    };
    let state = |files: &[(String, String)], steps: usize| {
        let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (&p[..], &t[..])).collect();
        crate::globs::MOST.set(steps);
        let got = join(&files);
        crate::globs::MOST.set(usize::MAX);
        ["m/app/Cargo.toml", "m/dev/Cargo.toml"].map(|m| got.state(m))
    };
    // Each of the packages has one folder above it with a manifest, and that
    // step has no part in the cap.
    let all = steps(&files("")) - 3;
    assert!((100..1000).contains(&all), "{all}");
    for most in 0..=all {
        let want = if most == all { AGREES } else { NOT_COMPARED };
        assert_eq!(state(&files(""), most), [want, want], "{most} of {all}");
        for stale in ["app", "dev", "lib"] {
            let got = state(&files(stale), most);
            assert!(!got.iter().any(|s| agrees(s)), "{stale}, {most}");
        }
    }
}

/// A path that leads out of the workspace, to a folder that is not there,
/// leads to no member.
#[test]
fn a_folder_that_is_gone_outside_the_workspace_leaves_no_member_open() {
    let of = |path: &str| {
        let m = format!(
            "[package]\nname = \"m\"\nversion = \"0.1.0\"\n\
             [dependencies]\ngone = {{ path = \"{path}\" }}\n"
        );
        let files = [
            ("w/Cargo.toml", "[workspace]\nmembers = [\"m\"]\n"),
            ("w/Cargo.lock", &lock(&[("m 0.1.0", &[])])[..]),
            ("w/m/Cargo.toml", &m),
            ("w/n/Cargo.toml", "[package]\nname = \"n\"\n"),
        ];
        join(&files).lockfile("w/n/Cargo.toml").to_string()
    };
    assert_eq!(of("../../gone"), "none");
    assert_eq!(of("../gone"), "w/Cargo.lock");
}

/// The features that are asked of a crate from elsewhere are looked at too.
#[test]
fn a_feature_of_a_crate_from_elsewhere_takes_a_step() {
    let of = |features: usize| {
        let all: Vec<String> = (0..features).map(|i| format!("\"f{i}\"")).collect();
        let a = format!(
            "[dependencies]\na = {{ version = \"1\", features = [{}] }}\n",
            all.join(", ")
        );
        steps(&[
            ("Cargo.toml".into(), app(&a)),
            ("Cargo.lock".into(), lock(&[("app 0.1.0", &[])])),
        ])
    };
    assert_eq!(of(50) - of(10), 40);
}

/// Many features can turn on a crate that has many declarations, each of
/// which is looked at each time.
#[test]
fn a_feature_takes_a_step_for_each_declaration_it_turns_on() {
    let of = |features: usize, declarations: usize| {
        let mut text = app("");
        for i in 0..declarations {
            text += &format!(
                "[target.t{i}.dependencies]\na = {{ version = \"1\", optional = true }}\n"
            );
        }
        text += "[features]\n";
        for i in 0..features {
            text += &format!("f{i} = [\"dep:a\"]\n");
        }
        steps(&[
            ("Cargo.toml".into(), text),
            ("Cargo.lock".into(), lock(&[("app 0.1.0", &[])])),
        ])
    };
    let more = |declarations| of(11, declarations) - of(10, declarations);
    assert_eq!(more(50) - more(40), 10);
}

/// A new member that declares nothing has no entry yet, and Cargo refuses the
/// lockfile with `--locked` for the whole workspace. It needs no package
/// itself, so all of its packages are known.
#[test]
fn a_new_member_without_dependencies_makes_the_lockfile_stale() {
    let of = |new: &str| {
        let member = ("m", "member", NEEDS_A);
        let other = ("o", "other", "");
        let got = workspace(
            "[workspace]\nmembers = [\"*\"]\n",
            &[member, other, ("new", "new", new)],
        );
        assert_eq!(got.starts("new/Cargo.toml"), [""; 0]);
        ["m", "o", "new"].map(|dir| got.state(&format!("{dir}/Cargo.toml")))
    };
    assert_eq!(of(""), [STALE, "read", "read"]);
    assert_eq!(of("[features]\nx = []"), [STALE, "read", "read"]);
    assert_eq!(of(NEEDS_A), [STALE, "read", NO_ENTRY]);
    // A lockfile that lacks an entry only because it was not understood does
    // not say that the member is new.
    let manifests = [
        ("Cargo.toml", "[workspace]\nmembers = [\"*\"]\n".to_string()),
        ("m/Cargo.toml", app(NEEDS_A)),
        (
            "new/Cargo.toml",
            "[package]\nname = \"new\"\nversion = \"0.1.0\"\n".to_string(),
        ),
    ];
    let a = registry("a 1.2.0");
    let whole = lock(&[(&a, &[]), ("app 0.1.0", &["a"])]);
    let broken = format!("{whole}\n[[package]]\nname = \"new\"\n");
    let state = |text: &str| {
        let mut files: Vec<(&str, &str)> = manifests.iter().map(|(p, t)| (*p, &t[..])).collect();
        files.push(("Cargo.lock", text));
        join(&files).state("m/Cargo.toml")
    };
    assert_eq!(state(&whole), STALE);
    assert_eq!(state(&broken), NOT_COMPARED);
}

/// What is listed and not asked for is only out of date if nothing in doubt can
/// ask for it.
#[test]
fn a_package_in_doubt_does_not_make_its_entry_stale() {
    let (a, b) = (registry("a 1.2.0"), registry("b 1.0.0"));
    let locked = lock(&[(&a, &[]), ("app 0.1.0", &["a", "b"]), (&b, &[])]);
    let of = |a: &str, rest: &str| {
        let manifest = app(&format!(
            "[dependencies]\na = {{ version = \"1\"{a} }}\n{rest}"
        ));
        pair(&manifest, &locked).state("Cargo.toml")
    };
    assert_eq!(of("", ""), STALE);
    // Not a feature: Cargo can take the manifest for something else.
    assert_eq!(of(", features = [7]", ""), NOT_COMPARED);
    let replace = "[replace]\n\"c:1.0.0\" = { path = \"c\" }";
    // What takes the place of a crate has its name, and that is not `b`.
    assert_eq!(of("", replace), STALE);
}

/// The work for one manifest grows with its length, not with the square of it.
#[test]
fn a_manifest_with_many_dependencies_takes_linear_time() {
    let of = |n: usize| {
        let names: Vec<String> = (0..n).map(|i| format!("c{i}")).collect();
        let deps: String = names.iter().map(|c| format!("{c} = \"1\"\n")).collect();
        let manifest = app(&format!("[dependencies]\n{deps}"));
        let ids: Vec<String> = names
            .iter()
            .map(|c| registry(&format!("{c} 1.0.0")))
            .collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut packages: Vec<Package<'_>> = vec![("app 0.1.0", &names)];
        packages.extend(ids.iter().map(|id| (id.as_str(), &[][..])));
        let locked = lock(&packages);
        let mut took = std::time::Duration::MAX;
        let mut steps = 0;
        for _ in 0..3 {
            let start = std::time::Instant::now();
            steps = crate::work::steps_of(|| {
                assert_eq!(pair(&manifest, &locked).state("Cargo.toml"), AGREES);
            });
            took = took.min(start.elapsed());
        }
        (steps, took)
    };
    let (few, many) = (of(1000), of(8000));
    // Each declaration and each entry counts at least once.
    assert!(few.0 > 2000 && many.0 < few.0 * 10, "{few:?} {many:?}");
    // For a loop that does not count its steps. It takes about 9 times as
    // long for 8 times the input, and with the square of it up to 64 times.
    // The best of three, and a wide limit: a busy machine is no fault.
    assert!(many.1 < few.1 * 45, "{few:?} {many:?}");
}

/// Cargo follows a link to a member, unless `exclude` leaves it out. An entry
/// of `members` without a wildcard is stronger than `exclude`, also for what
/// lies below it: the note on a link goes by the same rule as the search for
/// the workspace of a package.
#[test]
fn a_member_that_is_a_link_leaves_the_lockfile_in_doubt() {
    let run = |members: &str, exclude: &str, links: &[&str]| {
        let root = app(&format!(
            "[dependencies]\na = \"1\"\n[workspace]\nmembers = [{members}]\nexclude = [{exclude}]"
        ));
        let a = registry("a 1.2.0");
        let lock = lock(&[(&a, &[]), ("app 0.1.0", &["a"]), ("c 0.1.0", &[])]);
        let file = |path: &str, text: &str| SourceFile {
            path: path.into(),
            blob_oid: "b1".into(),
            kind: crate::parser::FileKind::Manifest,
            bytes: text.into(),
        };
        let c = "[package]\nname = \"c\"\nversion = \"0.1.0\"\n";
        let files = [
            file("Cargo.toml", &root),
            file("Cargo.lock", &lock),
            file("c/Cargo.toml", c),
        ];
        let id = crate::SnapshotId {
            repo_id: "acme/app".into(),
            ref_name: "refs/heads/main".into(),
            commit: "c1".into(),
        };
        let links: Vec<String> = links.iter().map(|l| (*l).to_string()).collect();
        let out = crate::EcosystemParser::parse(
            &crate::gomod_cargo::GoCargoParser,
            &crate::ParseInput {
                snapshot: &id,
                files: &files,
                unread: &[],
                gitlinks: &[],
                symlinks: &links,
                superproject_url: "https://example.test/x.git",
                limits: &Limits::DEFAULT,
            },
        );
        let link = crate::model::not_in_full::LINK;
        let noted = out.diagnostics.iter().any(|d| d.message == link);
        let state = out.locks[0].modules[0].state;
        (
            noted,
            state == StartsState::Partial(StartsReason::DeclarationNotCompared),
        )
    };
    let (known, doubt) = ((false, false), (true, true));
    assert_eq!(run(r#""c""#, "", &[]), known);
    assert_eq!(run(r#""c", "c/*""#, "", &["d/x"]), known);
    assert_eq!(run(r#""c", "c/*""#, "", &["c/x"]), doubt);
    // `c` takes in what lies below it, whatever is left out.
    assert_eq!(run(r#""c", "c/*""#, r#""c/x""#, &["c/x"]), doubt);
    assert_eq!(run(r#""c", "d/*""#, r#""d/x""#, &["d/x"]), known);
    assert_eq!(run(r#""c", "d/*""#, r#""d/y""#, &["d/x"]), doubt);
    // With a `\\` it leaves out a folder on Windows and none elsewhere.
    assert_eq!(run(r#""c", "d/*""#, r#""d\\x""#, &["d/x"]), doubt);
    // Cargo compares the text, so this is the start of no path.
    assert_eq!(run(r#""c", "d/*""#, r#""e/../d/x""#, &["d/x"]), doubt);
    // And `.` is that of all, in both lists.
    assert_eq!(run(r#"".", "c", "d/*""#, r#""d/x""#, &["d/x"]), doubt);
    assert_eq!(run(r#""c", "d/*""#, r#"".""#, &["d/x"]), known);
}

/// The states of the lockfiles in `a` and `b`, each with a workspace of these
/// members, and with these links in the tree.
fn two_workspaces(members: &str, links: &[&str]) -> Vec<bool> {
    let mut files = Vec::new();
    for dir in ["a", "b"] {
        let root = app(&format!(
            "[dependencies]\na = \"1\"\n[workspace]\nmembers = [{members}]"
        ));
        let a = registry("a 1.2.0");
        let lock = lock(&[(&a, &[]), ("app 0.1.0", &["a"]), ("c 0.1.0", &[])]);
        let c = "[package]\nname = \"c\"\nversion = \"0.1.0\"\n";
        for (path, text) in [
            ("Cargo.toml", &*root),
            ("Cargo.lock", &*lock),
            ("c/Cargo.toml", c),
        ] {
            files.push(SourceFile {
                path: format!("{dir}/{path}"),
                blob_oid: "b1".into(),
                kind: crate::parser::FileKind::Manifest,
                bytes: text.into(),
            });
        }
    }
    let id = crate::SnapshotId {
        repo_id: "acme/app".into(),
        ref_name: "refs/heads/main".into(),
        commit: "c1".into(),
    };
    let links: Vec<String> = links.iter().map(|l| (*l).to_string()).collect();
    let out = crate::EcosystemParser::parse(
        &crate::gomod_cargo::GoCargoParser,
        &crate::ParseInput {
            snapshot: &id,
            files: &files,
            unread: &[],
            gitlinks: &[],
            symlinks: &links,
            superproject_url: "https://example.test/x.git",
            limits: &Limits::DEFAULT,
        },
    );
    let doubt = StartsState::Partial(StartsReason::DeclarationNotCompared);
    let known = |l: &LockOccurrence| l.modules.iter().all(|m| m.state != doubt);
    out.locks.iter().map(known).collect()
}

/// A link is a reason to doubt the workspace that can have it for a member,
/// and no other one.
#[test]
fn a_link_in_one_workspace_leaves_the_others_alone() {
    let run = |links: &[&str]| two_workspaces(r#""c", "d/*""#, links);
    assert_eq!(run(&[]), [true, true]);
    assert_eq!(run(&["x/y", "a/x/y"]), [true, true]);
    for link in ["a/d/x", "a/d/x.rs", "a/d/\u{FFFD}", "a/d"] {
        assert_eq!(run(&[link]), [false, true], "{link}");
    }
}

/// For Cargo `.*` is also the folder itself: `c/.*` names `c`.
#[test]
fn a_glob_can_name_the_folder_that_it_starts_in() {
    assert_eq!(two_workspaces(r#""c/.*""#, &[]), [false, false]);
}

/// With too few steps the search ends on the way. How far it came goes by the
/// input alone.
#[test]
fn a_search_that_ends_early_is_the_same_each_time() {
    let n = 12;
    let crates: Vec<(String, String)> = (0..n)
        .map(|i| {
            let path = format!("x{i}/Cargo.toml");
            (path, app("").replace("app", &format!("x{i}")))
        })
        .collect();
    let deps: String = (0..n)
        .map(|i| format!("x{i} = {{ path = \"x{i}\", optional = true }}\n"))
        .collect();
    let features: String = (0..n).map(|i| format!("f{i} = [\"dep:x{i}\"]\n")).collect();
    let root = app(&format!(
        "[dependencies]\n{deps}[features]\n{features}[workspace]\nexclude = [{}]",
        (0..n)
            .map(|i| format!("\"x{i}\""))
            .collect::<Vec<_>>()
            .join(",")
    ));
    let locked = lock(&[("app 0.1.0", &["x0", "x1", "x2"]), ("x0 0.1.0", &[])]);
    let mut files = vec![("Cargo.toml", &*root), ("Cargo.lock", &*locked)];
    files.extend(crates.iter().map(|(p, t)| (&**p, &**t)));
    for steps in (0..1500).step_by(25) {
        crate::globs::MOST.set(steps);
        let first = join(&files).0.locks;
        for _ in 0..6 {
            assert!(join(&files).0.locks == first, "{steps}");
        }
    }
    crate::globs::MOST.set(usize::MAX);
}

/// Many patches can stand below one long text. It is looked at once.
#[test]
fn the_source_of_many_patches_is_read_once() {
    let of = |patches: usize| {
        let all: String = (0..patches)
            .map(|i| format!("p{i} = {{ git = \"https://host.example/o/p{i}\" }}\n"))
            .collect();
        let manifest = app(&format!("[patch.\"{}\"]\n{all}", "a".repeat(1000)));
        URLS_READ.set(0);
        pair(&manifest, &lock(&[("app 0.1.0", &[])]));
        URLS_READ.get()
    };
    assert_eq!([of(1), of(50)], [1, 1]);
}

/// A version that is longer than one in an entry can be is not compared with
/// those of the patches that nothing uses, however many patches lead to it.
#[test]
fn a_patch_with_a_version_that_is_too_long_is_not_compared() {
    let of = |digits: usize| {
        let version = format!("1.0.0-{}", "a".repeat(digits));
        let own = "[dependencies]\nb = \"1\"\n[patch.crates-io]\na = { path = \"a\" }";
        let b = registry("b 1.0.0");
        let text = lock(&[("app 0.1.0", &["b"]), (&b, &[])]);
        let text = format!("{text}\n[[patch.unused]]\nname = \"a\"\nversion = \"{version}\"\n");
        let a = format!("[package]\nname = \"a\"\nversion = \"{version}\"\n");
        let files = [
            ("Cargo.toml", &app(own)[..]),
            ("Cargo.lock", &text),
            ("a/Cargo.toml", &a),
        ];
        join(&files).state("Cargo.toml")
    };
    assert_eq!(of(10), AGREES);
    assert_eq!(of(300), NOT_COMPARED);
}

/// The source of a patch is an address only with `://` in it. Anything else is
/// the name of a registry, and what that stands for is not known.
#[test]
fn the_source_of_a_patch_is_an_address_or_a_name() {
    let of = |source: &str| {
        let git = "{ git = \"https://host.example/o/b\" }";
        let own = format!("[dependencies]\na = \"1\"\n[patch.\"{source}\"]\nb = {git}");
        let a = registry("a 1.0.0");
        pair(&app(&own), &lock(&[("app 0.1.0", &["a"]), (&a, &[])])).state("Cargo.toml")
    };
    // The lockfile knows nothing of the patch.
    assert_eq!(of("https://host.example/o/c"), STALE);
    assert_eq!(of("corp"), NOT_COMPARED);
    assert_eq!(of("corp:internal"), NOT_COMPARED);
}

/// Many keys can stand below one long name of a table, as the patches of one
/// source do. The name is looked up once for all of them.
#[test]
fn the_name_of_a_table_is_looked_up_once_for_all_its_keys() {
    use crate::gomod_cargo::toml;
    const LONG: usize = 10_000;
    let of = |keys: usize| {
        let all: String = (0..keys).map(|i| format!("p{i} = 1\n")).collect();
        let text = format!("[patch.\"{}\"]\n{all}[x]\ny.z = 2\n", "a".repeat(LONG));
        toml::LOOKED_UP.set(0);
        let table = toml::parse(&text, 8).unwrap();
        let patches = table.table("patch").unwrap().entries();
        let toml::Value::Table(below) = &patches[0].value else {
            panic!("no table");
        };
        assert_eq!(below.entries().len(), keys);
        let y = table.table("x").and_then(|x| x.table("y"));
        assert!(y.is_some_and(|y| y.get("z").is_some()));
        toml::LOOKED_UP.get()
    };
    let (one, many) = (of(1), of(500));
    assert!((LONG..4 * LONG).contains(&one), "{one}");
    assert_eq!(many, one);
}

/// Cargo takes a patch from the list of unused ones once nothing gives it any
/// more, and refuses a lockfile with `--locked` that still has it.
#[test]
fn an_unused_patch_that_is_gone_is_stale() {
    let path = "[patch.crates-io]\nb = { path = \"fork\" }";
    let git = "[patch.crates-io]\nb = { git = \"https://host.example/o/b\" }";
    let named = "[patch.crates-io]\nb = { registry = \"corp\", version = \"1\" }";
    let of = |patch: &str, unused: &[&str]| {
        let list = unused.iter().map(|u| {
            let (version, source) = u.split_once(' ').unwrap_or((u, ""));
            let source = match source {
                "" => String::new(),
                source => format!("source = \"{source}\"\n"),
            };
            format!("\n[[patch.unused]]\nname = \"b\"\nversion = \"{version}\"\n{source}")
        });
        patched(
            patch,
            &registry("b 1.0.0"),
            &[],
            FORK,
            &list.collect::<String>(),
        )
    };
    let from_git = "1.1.0 git+https://host.example/o/b#0123";
    assert_eq!(of("", &[]), AGREES);
    assert_eq!(of("", &["1.1.0"]), STALE);
    assert_eq!(of("", &[from_git]), STALE);
    assert_eq!(of(path, &["1.1.0"]), AGREES);
    assert_eq!(of(path, &["1.1.0", "1.2.0"]), STALE);
    assert_eq!(of(path, &["1.1.0", from_git]), STALE);
    assert_eq!(of(git, &[from_git]), AGREES);
    assert_eq!(of(git, &[from_git, "1.1.0"]), STALE);
    // What this one gives is not known.
    assert_eq!(of(named, &["1.1.0"]), NOT_COMPARED);
}
