//! Fixtures for the lockfile-ecosystem facts (design build-facts §2.3–§2.7,
//! §9a, §9c), run through the real parsers.

use super::agreement::snapshot_report;
use super::eco::{all_in_doubt, resolve_snapshot};
use super::{CheckKind, Fact, ModuleFacts, Role, Slot, ValueKind};
use crate::model::{Ecosystem, Resolution, SnapshotId};

fn snap() -> SnapshotId {
    SnapshotId {
        repo_id: "example.test/acme".into(),
        ref_name: "refs/heads/main".into(),
        commit: "c0".into(),
    }
}

fn facts_of(spec: &[(&str, &str)]) -> (Vec<(usize, ModuleFacts)>, crate::SnapshotResult) {
    let s = crate::snapshot_from_files(&snap(), spec);
    (resolve_snapshot(&s.facts.eco, &s.output, &s.snapshot), s)
}

fn fact<'a>(all: &'a [(usize, ModuleFacts)], manifest: &str, name: &str, nth: usize) -> &'a Fact {
    all.iter()
        .filter(|(_, m)| m.manifest_path == manifest)
        .flat_map(|(_, m)| &m.facts)
        .filter(|f| f.name == name)
        .nth(nth)
        .unwrap_or_else(|| panic!("no fact {name} #{nth} in {manifest}"))
}

/// The candidate the §5.3 walk selects (every source is local here).
fn value(f: &Fact, slot: Slot) -> (Option<String>, ValueKind) {
    let sources: Vec<super::Source> = vec![
        super::Source {
            seq: 0,
            kind: super::SourceKind::Lockfile,
            blocking: false,
            local: true,
            ga: None,
            version: None,
            cite: super::Cite::new(&snap(), "lock", None, "b"),
            publishers: Vec::new(),
            under: None,
            notes: Vec::new(),
        },
        super::Source {
            seq: 1,
            kind: super::SourceKind::SelfModule,
            blocking: false,
            local: true,
            ga: None,
            version: None,
            cite: super::Cite::new(&snap(), "m", None, "b"),
            publishers: Vec::new(),
            under: None,
            notes: Vec::new(),
        },
    ];
    let s = super::select_all(&sources, f, slot).expect("selected");
    (s.value, s.kind)
}

fn has_note(f: &Fact, p: &str) -> bool {
    f.notes.iter().any(|n| n.starts_with(p))
}

const PNPM_WS: &str = "packages:\n  - 'packages/*'\ncatalog:\n  react: ^18.2.0\n";

const ROOT_PKG: &str = r#"{"name": "root", "private": true,
  "pnpm": {"overrides": {"lodash": "4.17.21"}},
  "devDependencies": {"typescript": "^5.4.0"}}"#;

const PKG_A: &str = r#"{"name": "@acme/a", "version": "1.4.2",
  "dependencies": {
    "react": "catalog:",
    "lodash": "^3.0.0",
    "chalk": "^5.0.0",
    "newdep": "^2.0.0",
    "ms": "^2.0.0",
    "semver": "7",
    "qs": "6.10.0"
  }}"#;

// A member with its own (ignored by pnpm) `workspaces` field.
const PKG_B: &str = r#"{"name": "@acme/b", "version": "0.1.0", "workspaces": ["x"],
  "dependencies": {"@acme/a": "workspace:^", "debug": "^4.3.0"}}"#;

const PNPM_LOCK: &str = "lockfileVersion: '9.0'

overrides:
  qs@<6.11.0: 6.11.0

importers:

  .:
    devDependencies:
      typescript:
        specifier: ^5.4.0
        version: 5.4.5

  packages/a:
    dependencies:
      chalk:
        specifier: ^4.0.0
        version: 4.1.2
      lodash:
        specifier: ^3.0.0
        version: 4.17.21
      ms:
        specifier: ^2.0.0
        version: 3.0.0
      qs:
        specifier: 6.10.0
        version: 6.11.0
      react:
        specifier: 'catalog:'
        version: 18.2.0
      semver:
        specifier: '7'
        version: 7.6.0

  packages/b:
    dependencies:
      '@acme/a':
        specifier: workspace:^
        version: link:../a
      debug:
        specifier: ^4.3.0
        version: 4.3.4(supports-color@8.1.1)

packages:

  chalk@4.1.2:
    resolution: {integrity: sha512-x}
";

fn npm_spec() -> Vec<(&'static str, &'static str)> {
    vec![
        ("package.json", ROOT_PKG),
        ("pnpm-workspace.yaml", PNPM_WS),
        ("pnpm-lock.yaml", PNPM_LOCK),
        ("packages/a/package.json", PKG_A),
        ("packages/b/package.json", PKG_B),
        (
            "tools/package.json",
            r#"{"name": "tools", "private": true, "dependencies": {"zx": "^8.0.0"}}"#,
        ),
        ("tools/bun.lock", "{}"),
        (
            "legacy/package.json",
            r#"{"name": "legacy", "private": true, "dependencies": {"left-pad": "^1.0.0"}}"#,
        ),
        (
            "legacy/package-lock.json",
            r#"{"name": "legacy", "lockfileVersion": 1,
  "dependencies": {"left-pad": {"version": "2.0.0"}}}"#,
        ),
    ]
}

#[test]
fn npm_lock_beats_declaration_and_keeps_it() {
    let (all, _) = facts_of(&npm_spec());
    let a = "packages/a/package.json";
    // catalog: resolved through pnpm-workspace.yaml, locked by pnpm-lock.
    let react = fact(&all, a, "react", 0);
    assert_eq!(react.role, Role::Direct);
    assert_eq!(
        value(react, Slot::Declared),
        (Some("^18.2.0".into()), ValueKind::Range)
    );
    assert_eq!(
        value(react, Slot::Build),
        (Some("18.2.0".into()), ValueKind::Exact)
    );
    assert_eq!(react.check, CheckKind::LockWithinRange);
    assert!(
        react
            .candidates
            .iter()
            .any(|c| c.hops.iter().any(|h| h.role == "catalog")),
        "catalog hop"
    );
    // A partial `7` is a range in npm, not an exact version.
    let semver = fact(&all, a, "semver", 0);
    assert_eq!(value(semver, Slot::Declared).1, ValueKind::Range);
    assert_eq!(semver.check, CheckKind::LockWithinRange);
    // A peer-suffixed pnpm version is reduced to the version.
    let debug = fact(&all, "packages/b/package.json", "debug", 0);
    assert_eq!(value(debug, Slot::Build).0.as_deref(), Some("4.3.4"));
}

#[test]
fn npm_workspace_member_links_and_rewrites_for_consumers() {
    let (all, _) = facts_of(&npm_spec());
    // `@acme/b` has its own `workspaces` field; pnpm ignores it, so its
    // dependencies still join the root pnpm-lock (js.rs membership fix).
    let b = "packages/b/package.json";
    let debug = fact(&all, b, "debug", 0);
    assert_eq!(debug.check, CheckKind::LockWithinRange);
    let link = fact(&all, b, "@acme/a", 0);
    assert_eq!(link.check, CheckKind::Agree);
    assert_eq!(
        value(link, Slot::Build),
        (Some("1.4.2".into()), ValueKind::Exact)
    );
    assert_eq!(
        value(link, Slot::Consumer),
        (Some("^1.4.2".into()), ValueKind::Range)
    );
}

#[test]
fn npm_disagreements_are_classified_by_evidence() {
    let (_, s) = facts_of(&npm_spec());
    let r = snapshot_report(&s.facts.eco, &s.output, &s.snapshot);
    let cat = |name: &str| {
        r.rows
            .iter()
            .find(|x| x.name == name)
            .map(|x| (x.bucket.clone(), x.category.clone()))
            .unwrap_or_else(|| panic!("no row {name}: {r:#?}"))
    };
    // Override present (pnpm.overrides) and lock outside the declaration.
    assert_eq!(
        cat("lodash"),
        ("lock_outside_declared".into(), "override".into())
    );
    // The lock recorded another specifier: written for an older manifest.
    assert_eq!(
        cat("chalk"),
        ("lock_outside_declared".into(), "stale_lock".into())
    );
    // An override only pnpm-lock records (pnpm-workspace.yaml overrides).
    assert_eq!(
        cat("qs"),
        ("lock_outside_declared".into(), "override".into())
    );
    // Not in the lockfile at all.
    assert_eq!(
        cat("newdep"),
        ("lock_missing".into(), "absent_from_lock".into())
    );
    // bun.lock is recognized but not parsed.
    assert_eq!(cat("zx"), ("lock_unparsed".into(), "lock_unparsed".into()));
    // The lock records the manifest's specifier and itself resolves it to
    // a version outside it: the lockfile contradicts itself.
    assert_eq!(
        cat("ms"),
        ("lock_outside_declared".into(), "lock_inconsistent".into())
    );
    // package-lock v1 records no specifier, but resolves the name to the
    // entry used: npm would have rewritten it for this declaration.
    assert_eq!(
        cat("left-pad"),
        ("lock_outside_declared".into(), "stale_lock".into())
    );
    assert!(r.unexplained().is_empty(), "{:#?}", r.unexplained());
}

const CARGO_ROOT: &str = r#"[workspace]
members = ["app"]

[patch.crates-io]
foo = { path = "vendor/foo" }
"#;

const CARGO_APP: &str = r#"[package]
name = "app"
version = "0.1.0"

[dependencies]
rand = "0.8"
old-rand = { package = "rand", version = "0.7" }
serde = "=1.0"
gitdep = { git = "https://example.test/g.git" }
foo = "1"
extra = "1"
"#;

const CARGO_LOCK: &str = r#"version = 3

[[package]]
name = "app"
version = "0.1.0"
dependencies = [
 "foo",
 "gitdep",
 "rand 0.7.3",
 "rand 0.8.5",
 "serde",
]

[[package]]
name = "foo"
version = "1.0.0"

[[package]]
name = "gitdep"
version = "0.2.0"
source = "git+https://example.test/g.git#abc"

[[package]]
name = "rand"
version = "0.7.3"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "rand"
version = "0.8.5"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "serde"
version = "1.0.200"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "extra"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#;

#[test]
fn cargo_two_incompatible_versions_join_by_requirement() {
    let (all, _) = facts_of(&[
        ("Cargo.toml", CARGO_ROOT),
        ("app/Cargo.toml", CARGO_APP),
        ("Cargo.lock", CARGO_LOCK),
    ]);
    let m = "app/Cargo.toml";
    let builds: Vec<Option<String>> = (0..2)
        .map(|i| value(fact(&all, m, "rand", i), Slot::Build).0)
        .collect();
    assert!(builds.contains(&Some("0.8.5".into())), "{builds:?}");
    assert!(builds.contains(&Some("0.7.3".into())), "{builds:?}");
    for i in 0..2 {
        assert_eq!(fact(&all, m, "rand", i).check, CheckKind::LockWithinRange);
    }
    // `=1.0` names every 1.0.x.
    let serde = fact(&all, m, "serde", 0);
    assert_eq!(value(serde, Slot::Declared).1, ValueKind::Range);
    assert_eq!(serde.check, CheckKind::LockWithinRange);
    // A git dependency is not a registry requirement.
    let g = fact(&all, m, "gitdep", 0);
    assert_eq!(value(g, Slot::Declared).1, ValueKind::Unresolved);
    assert_eq!(g.check, CheckKind::LockUnchecked);
    assert_eq!(value(g, Slot::Build).0.as_deref(), Some("0.2.0"));
    // `[patch]` is recorded with its hop.
    let foo = fact(&all, m, "foo", 0);
    assert!(has_note(foo, "patched path vendor/foo"), "{:?}", foo.notes);
    // In the lock, but not in `app`'s own entry: added after the lock.
    let extra = fact(&all, m, "extra", 0);
    assert_eq!(extra.check, CheckKind::LockMissing);
    assert!(
        has_note(extra, "lock_entry_lacks_dependency"),
        "{:?}",
        extra.notes
    );
}

const GO_MOD: &str = "module example.test/svc

go 1.21

toolchain go1.22.1

require (
\texample.test/a v1.2.0
\texample.test/b v0.3.0 // indirect
\texample.test/c v1.0.0
)

replace example.test/c => example.test/c2 v1.1.0

replace example.test/a v1.1.0 => example.test/x v9.0.0

exclude example.test/a v1.0.0
";

#[test]
fn go_directive_replace_and_sum() {
    let (all, _) = facts_of(&[
        ("go.mod", GO_MOD),
        (
            "go.sum",
            "example.test/a v1.2.0/go.mod h1:x=\nexample.test/a v1.2.0 h1:y=\n",
        ),
        (
            "old/go.mod",
            "module example.test/old\n\ngo 1.16\n\nrequire example.test/a v1.2.0\n",
        ),
    ]);
    let a = fact(&all, "go.mod", "example.test/a", 0);
    assert_eq!(
        value(a, Slot::Build),
        (Some("v1.2.0".into()), ValueKind::Exact)
    );
    assert!(has_note(a, "sum_present"));
    assert!(has_note(a, "exclude v1.0.0"));
    // The version-specific replace does not apply to v1.2.0.
    assert!(!has_note(a, "replaced_by"));
    // Module-wide replace: build is the replacement, declared the require.
    let c = fact(&all, "go.mod", "example.test/c", 0);
    assert_eq!(value(c, Slot::Declared).0.as_deref(), Some("v1.0.0"));
    assert_eq!(
        value(c, Slot::Build).0.as_deref(),
        Some("example.test/c2@v1.1.0")
    );
    assert!(
        c.candidates
            .iter()
            .any(|x| x.slot == Slot::Build && x.hops.iter().any(|h| h.role == "replace"))
    );
    // `// indirect`: transitive, still in the build list.
    let b = fact(&all, "go.mod", "example.test/b", 0);
    assert_eq!(b.role, Role::LockOnly);
    assert!(has_note(b, "sum_missing"));
    let tc = fact(&all, "go.mod", "go:toolchain", 0);
    assert_eq!(value(tc, Slot::Build).0.as_deref(), Some("1.22.1"));
    // Below go 1.17 a require is a minimum, not the selected version.
    let old = fact(&all, "old/go.mod", "example.test/a", 0);
    assert_eq!(
        value(old, Slot::Build),
        (Some(">=v1.2.0".into()), ValueKind::Range)
    );
}

#[test]
fn nuget_cpm_lowest_applicable_and_per_framework_lock() {
    let (all, _) = facts_of(&[
        (
            "Directory.Packages.props",
            r#"<Project>
  <PropertyGroup><ManagePackageVersionsCentrally>true</ManagePackageVersionsCentrally></PropertyGroup>
  <ItemGroup>
    <PackageVersion Include="Newtonsoft.Json" Version="13.0.1" />
  </ItemGroup>
</Project>"#,
        ),
        (
            "App/App.csproj",
            r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup><TargetFrameworks>net8.0;net6.0</TargetFrameworks></PropertyGroup>
  <ItemGroup>
    <PackageReference Include="Newtonsoft.Json" />
  </ItemGroup>
</Project>"#,
        ),
        (
            "App/packages.lock.json",
            r#"{"version": 1, "dependencies": {
  "net8.0": {
    "Newtonsoft.Json": {"type": "Direct", "requested": "[13.0.1, )", "resolved": "13.0.3"},
    "System.Memory": {"type": "Transitive", "resolved": "4.5.5"}
  },
  "net6.0": {
    "Newtonsoft.Json": {"type": "Direct", "requested": "[13.0.1, )", "resolved": "13.0.1"}
  }}}"#,
        ),
    ]);
    let m = "App/App.csproj";
    let nj = fact(&all, m, "newtonsoft.json", 0);
    assert_eq!(
        value(nj, Slot::Declared),
        (Some("13.0.1".into()), ValueKind::Exact)
    );
    assert!(has_note(nj, "nuget_lowest_applicable"));
    // Two frameworks resolve two versions: the build value is the set.
    assert_eq!(
        value(nj, Slot::Build),
        (Some("13.0.1 || 13.0.3".into()), ValueKind::Range)
    );
    assert!(has_note(nj, "per_tfm"), "{:?}", nj.notes);
    assert_eq!(nj.check, CheckKind::LockWithinRange);
    let mem = fact(&all, m, "system.memory", 0);
    assert_eq!(mem.role, Role::LockOnly);
}

const PYPROJECT: &str = r#"[project]
name = "py"
version = "1.0"
dependencies = [
    "requests>=2.30",
    "typed-ast>=1.5; python_version<'3.8'",
]

[project.optional-dependencies]
extra = ["rich"]

[build-system]
requires = ["hatchling"]
"#;

const UV_LOCK: &str = r#"version = 1
requires-python = ">=3.9"
resolution-markers = [
    "python_full_version >= '3.12'",
    "python_full_version < '3.12'",
]

[[package]]
name = "py"
version = "1.0"
source = { editable = "." }
dependencies = [
    { name = "requests" },
]

[package.metadata]
requires-dist = [
    { name = "requests", specifier = ">=2.30" },
]

[[package]]
name = "requests"
version = "2.31.0"
source = { registry = "https://pypi.org/simple" }
resolution-markers = [
    "python_full_version < '3.12'",
]

[[package]]
name = "requests"
version = "2.32.3"
source = { registry = "https://pypi.org/simple" }
resolution-markers = [
    "python_full_version >= '3.12'",
]
"#;

#[test]
fn python_forks_markers_pins_and_build_requires() {
    let (all, s) = facts_of(&[
        ("pyproject.toml", PYPROJECT),
        ("uv.lock", UV_LOCK),
        ("docs/requirements.txt", "sphinx==7.0.1\n"),
    ]);
    let req = all
        .iter()
        .flat_map(|(_, m)| &m.facts)
        .find(|f| f.name == "requests" && f.role == Role::Direct)
        .expect("requests");
    // uv marker forks: two locked versions, both inside the declaration.
    assert_eq!(
        value(req, Slot::Build),
        (Some("2.31.0 || 2.32.3".into()), ValueKind::Range)
    );
    assert!(has_note(req, "lock_multi_version"));
    assert_eq!(req.check, CheckKind::LockWithinRange);
    let sphinx = all
        .iter()
        .flat_map(|(_, m)| &m.facts)
        .find(|f| f.name == "sphinx")
        .expect("sphinx");
    assert!(has_note(sphinx, "requirements_pin"));
    assert_eq!(sphinx.check, CheckKind::Agree);
    let r = snapshot_report(&s.facts.eco, &s.output, &s.snapshot);
    let cat = |name: &str| {
        r.rows
            .iter()
            .find(|x| x.name == name)
            .map(|x| x.category.clone())
            .unwrap_or_else(|| panic!("no row {name}: {r:#?}"))
    };
    assert_eq!(cat("typed-ast"), "marker_excluded");
    assert_eq!(cat("rich"), "optional_or_peer");
    assert!(r.unexplained().is_empty(), "{:#?}", r.unexplained());
    // Build requirements are never in a Python lockfile.
    let hatch = all
        .iter()
        .flat_map(|(_, m)| &m.facts)
        .find(|f| f.name == "hatchling")
        .expect("hatchling");
    assert_eq!(hatch.check, CheckKind::NoLock);
}

#[test]
fn planted_disagreement_without_evidence_is_unexplained() {
    // uv records the same specifier the manifest has, and locks a version
    // outside it: no rule explains that, so the gate must catch it.
    let (_, s) = facts_of(&[
        (
            "pyproject.toml",
            "[project]\nname = \"p\"\nversion = \"1\"\ndependencies = [\"foo>=2\"]\n",
        ),
        (
            "uv.lock",
            "version = 1\n\n[[package]]\nname = \"p\"\nversion = \"1\"\nsource = { editable = \".\" }\ndependencies = [\n    { name = \"foo\" },\n]\n\n[package.metadata]\nrequires-dist = [\n    { name = \"foo\", specifier = \">=2\" },\n]\n\n[[package]]\nname = \"foo\"\nversion = \"1.0\"\nsource = { registry = \"https://pypi.org/simple\" }\n",
        ),
    ]);
    let r = snapshot_report(&s.facts.eco, &s.output, &s.snapshot);
    let names: Vec<&str> = r.unexplained().iter().map(|x| x.name.as_str()).collect();
    assert_eq!(names, vec!["foo"], "{r:#?}");
}

#[test]
fn eco_facts_reach_the_store_joined_to_dependency_rows() {
    let s = crate::snapshot_from_files(
        &snap(),
        &[
            ("Cargo.toml", CARGO_ROOT),
            ("app/Cargo.toml", CARGO_APP),
            ("Cargo.lock", CARGO_LOCK),
        ],
    );
    let mut corpus = crate::Corpus::default();
    corpus.repos.push(crate::RepoMeta {
        repo_id: "example.test/acme".into(),
        clone_url: "https://example.test/acme.git".into(),
        ref_commits: vec!["c0".into()],
        ref_names: vec!["refs/heads/main".into()],
        default_branch: "refs/heads/main".into(),
        history: Default::default(),
    });
    corpus.snapshots.push(s);
    let resolved = crate::resolve::resolve(&mut corpus);
    let mut conn = rusqlite::Connection::open_in_memory().expect("db");
    crate::store::write_conn(&mut conn, &corpus, &resolved, &[]).expect("write");
    let (n, joined): (i64, i64) = conn
        .query_row(
            "SELECT count(*), count(dependency_id) FROM bf_fact
              WHERE ecosystem = 'cargo' AND role = 'direct'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("count");
    assert!(n >= 5, "{n}");
    assert_eq!(n, joined, "every direct fact joins its declaring row");
    let check: String = conn
        .query_row(
            "SELECT check_kind FROM bf_fact WHERE name = 'serde'",
            [],
            |r| r.get(0),
        )
        .expect("serde");
    assert_eq!(check, "lock_within_range");
}

#[test]
fn hostile_lock_inputs_do_not_panic() {
    let junk = "\u{0}\u{1}[[[{{{\n".repeat(64);
    let (_, s) = facts_of(&[
        (
            "package.json",
            r#"{"name":"x","dependencies":{"a":"^1"},"overrides":{"a":{"b":{"c":{"d":{"e":{"f":{"g":{"h":"1"}}}}}}}}}"#,
        ),
        ("pnpm-lock.yaml", &junk),
        (
            "Cargo.toml",
            "[package]\nname=\"x\"\nversion=\"1.0.0\"\n[patch.\"a.b\".c]\npath=\"..\"\n",
        ),
        ("Cargo.lock", &junk),
        ("go.mod", "module x\ngo\ngo 1.x.y\nreplace => \n"),
        ("go.sum", &junk),
        ("P/packages.lock.json", &junk),
        ("uv.lock", &junk),
    ]);
    let _ = snapshot_report(&s.facts.eco, &s.output, &s.snapshot);
}

/// The agreement gate over a real corpus (design §9a): every declared row
/// a lockfile also covers agrees, or its disagreement has a category.
/// `LF_AGREEMENT_MANIFEST=/…/manifests/T0.json cargo test -p
/// lanternfish-deps agreement_gate -- --ignored --nocapture`
#[test]
#[ignore = "needs the corpus mirrors; set LF_AGREEMENT_MANIFEST"]
fn agreement_gate_on_corpus() {
    let Ok(path) = std::env::var("LF_AGREEMENT_MANIFEST") else {
        return;
    };
    let manifest = lanternfish_core::Manifest::load(std::path::Path::new(&path)).expect("manifest");
    let owned = crate::default_parsers();
    let parsers: Vec<&dyn crate::EcosystemParser> = owned.iter().map(|p| p.as_ref()).collect();
    let corpus = crate::extract_corpus(&manifest, &[], &parsers, &crate::Limits::DEFAULT, |_| {})
        .expect("extract");
    let r = super::agreement::corpus_report(&corpus);
    println!("{}", r.render(5));
    let bad = r.unexplained();
    assert!(bad.is_empty(), "{bad:#?}");
    // Every ecosystem with lockfiles has agreeing facts.
    for e in [Ecosystem::Npm, Ecosystem::Cargo] {
        let agree = r
            .counts
            .get(e.as_str())
            .and_then(|b| b.get("agree"))
            .map(|c| c.values().sum::<u64>())
            .unwrap_or(0);
        assert!(agree > 0, "{e}: no agreeing facts");
    }
}

#[test]
fn cargo_crate_outside_the_members_is_not_lock_covered() {
    let (all, _) = facts_of(&[
        ("Cargo.toml", CARGO_ROOT),
        ("app/Cargo.toml", CARGO_APP),
        ("Cargo.lock", CARGO_LOCK),
        (
            "tools/bench/Cargo.toml",
            "[package]\nname = \"bench\"\nversion = \"0.1.0\"\n\n[dependencies]\ncriterion = \"0.5\"\n",
        ),
    ]);
    let c = fact(&all, "tools/bench/Cargo.toml", "criterion", 0);
    assert_eq!(c.check, CheckKind::NoLock, "{:?}", c.notes);
    assert!(!has_note(c, "stale_lock_member_missing"));
}

#[test]
fn unexpanded_and_template_versions_are_unresolved_not_ranges() {
    use super::eco::decl_value;
    let d = decl_value(Ecosystem::Nuget, Some("$(GoogleProtobufVersion)"), false);
    assert_eq!(d.kind, ValueKind::Unresolved);
    assert_eq!(
        d.reason.as_deref(),
        Some("unevaluated_expression $(GoogleProtobufVersion)")
    );
    let t = decl_value(Ecosystem::Nuget, Some("__ASPIRE_VERSION__"), false);
    assert_eq!(t.kind, ValueKind::Unresolved);
    assert_eq!(
        t.reason.as_deref(),
        Some("unparsed_version __ASPIRE_VERSION__")
    );
    // Near misses: real NuGet ranges and versions keep their kinds.
    assert_eq!(
        decl_value(Ecosystem::Nuget, Some("[1.0,2.0)"), false).kind,
        ValueKind::Range
    );
    assert_eq!(
        decl_value(Ecosystem::Nuget, Some("1.2.*"), false).kind,
        ValueKind::Range
    );
    assert_eq!(
        decl_value(Ecosystem::Nuget, Some("4.7.0"), false).kind,
        ValueKind::Exact
    );
    assert_eq!(
        decl_value(Ecosystem::Cargo, Some("${v}"), false).kind,
        ValueKind::Unresolved
    );
}

#[test]
fn nuget_conditional_central_versions_are_all_kept() {
    let props = |cond: &str| {
        format!(
            r#"<Project>
  <PropertyGroup><ManagePackageVersionsCentrally>true</ManagePackageVersionsCentrally></PropertyGroup>
  <ItemGroup>
    <PackageVersion Include="Microsoft.Extensions.Logging" Version="8.0.1" />
  </ItemGroup>
  <ItemGroup{cond}>
    <PackageVersion Update="Microsoft.Extensions.Logging" Version="10.0.14" />
  </ItemGroup>
</Project>"#
        )
    };
    let app = r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup><TargetFrameworks>net8.0;net10.0</TargetFrameworks></PropertyGroup>
  <ItemGroup>
    <PackageReference Include="Microsoft.Extensions.Logging" />
  </ItemGroup>
</Project>"#;
    // Per-TFM Update: the build selects one of the two.
    let with = props(" Condition=\" '$(TargetFramework)' == 'net10.0' \"");
    let (all, _) = facts_of(&[("Directory.Packages.props", &with), ("App/App.csproj", app)]);
    let f = fact(&all, "App/App.csproj", "microsoft.extensions.logging", 0);
    let b = f.candidates.iter().find(|c| c.slot == Slot::Build).unwrap();
    assert_eq!(b.kind, ValueKind::Range, "{b:?}");
    assert_eq!(b.value.as_deref(), Some("8.0.1 || 10.0.14"));
    // Near miss: an unconditional Update replaces the version.
    let without = props("");
    let (all, _) = facts_of(&[
        ("Directory.Packages.props", &without),
        ("App/App.csproj", app),
    ]);
    let f = fact(&all, "App/App.csproj", "microsoft.extensions.logging", 0);
    let b = f.candidates.iter().find(|c| c.slot == Slot::Build).unwrap();
    assert_eq!(
        (b.kind, b.value.as_deref()),
        (ValueKind::Exact, Some("10.0.14"))
    );
}

/// A package that only some builds use has a note beside its version.
#[test]
fn a_nuget_reference_under_a_condition_is_noted() {
    for (condition, noted) in [
        ("", false),
        ("Condition=\"'$(TargetFramework)' == 'net8.0'\"", true),
    ] {
        let app = format!(
            "<Project Sdk=\"Microsoft.NET.Sdk\"><ItemGroup><PackageReference Include=\"X\" Version=\"1.0.0\" {condition}/></ItemGroup></Project>"
        );
        let (all, _) = facts_of(&[("App/App.csproj", &app)]);
        let f = fact(&all, "App/App.csproj", "x", 0);
        assert_eq!(has_note(f, "conditional_declaration"), noted, "{condition}");
    }
}

#[test]
fn go_work_makes_a_member_require_a_lower_bound() {
    let (all, _) = facts_of(&[
        ("go.work", "go 1.22\n\nuse (\n\t./a\n\t./b\n)\n"),
        (
            "a/go.mod",
            "module example.test/a\n\ngo 1.22\n\nrequire example.test/x v1.2.0\n",
        ),
        (
            "b/go.mod",
            "module example.test/b\n\ngo 1.22\n\nrequire example.test/x v1.5.0\n",
        ),
        (
            "solo/go.mod",
            "module example.test/solo\n\ngo 1.22\n\nrequire example.test/x v1.2.0\n",
        ),
    ]);
    let a = fact(&all, "a/go.mod", "example.test/x", 0);
    assert_eq!(
        value(a, Slot::Build),
        (Some(">=v1.2.0".into()), ValueKind::Range)
    );
    assert!(has_note(a, "go_work_mvs"));
    // Near miss: go.work covers solo/ too (`use` or not, never exact).
    let solo = fact(&all, "solo/go.mod", "example.test/x", 0);
    assert_eq!(value(solo, Slot::Build).1, ValueKind::Range);
    // Without a go.work the require is the selected version.
    let (all, _) = facts_of(&[(
        "a/go.mod",
        "module example.test/a\n\ngo 1.22\n\nrequire example.test/x v1.2.0\n",
    )]);
    let a = fact(&all, "a/go.mod", "example.test/x", 0);
    assert_eq!(
        value(a, Slot::Build),
        (Some("v1.2.0".into()), ValueKind::Exact)
    );
}

#[test]
fn go_replace_precedence_is_version_specific_first_not_file_order() {
    let gomod = |reps: &str| {
        format!("module example.test/m\n\ngo 1.22\n\nrequire example.test/y v1.0.0\n\n{reps}")
    };
    // Versioned first, wildcard last: the versioned one still wins.
    let (all, _) = facts_of(&[(
        "go.mod",
        &gomod(
            "replace example.test/y v1.0.0 => example.test/yfork v1.0.1\n\
             replace example.test/y => example.test/yfork2 v2.0.0\n",
        ),
    )]);
    let y = fact(&all, "go.mod", "example.test/y", 0);
    assert_eq!(
        value(y, Slot::Build).0.as_deref(),
        Some("example.test/yfork@v1.0.1")
    );
    let rep = y
        .candidates
        .iter()
        .find(|c| c.slot == Slot::Build)
        .and_then(|c| c.hops.iter().find(|h| h.role == "replace"))
        .expect("replace hop");
    assert_eq!(rep.at.line, Some(7));
    // Wildcard first: same answer.
    let (all, _) = facts_of(&[(
        "go.mod",
        &gomod(
            "replace example.test/y => example.test/yfork2 v2.0.0\n\
             replace example.test/y v1.0.0 => example.test/yfork v1.0.1\n",
        ),
    )]);
    let y = fact(&all, "go.mod", "example.test/y", 0);
    assert_eq!(
        value(y, Slot::Build).0.as_deref(),
        Some("example.test/yfork@v1.0.1")
    );
    // A go.work replace overrides the member's version-specific one.
    let (all, _) = facts_of(&[
        (
            "go.work",
            "go 1.22\n\nuse ./m\n\nreplace example.test/y => example.test/wfork v3.0.0\n",
        ),
        (
            "m/go.mod",
            &gomod("replace example.test/y v1.0.0 => example.test/yfork v1.0.1\n"),
        ),
    ]);
    let y = fact(&all, "m/go.mod", "example.test/y", 0);
    assert_eq!(
        value(y, Slot::Build).0.as_deref(),
        Some("example.test/wfork@v3.0.0")
    );
    // Inside a go.work a version-specific replace may or may not apply.
    let (all, _) = facts_of(&[
        ("go.work", "go 1.22\n\nuse ./m\n"),
        (
            "m/go.mod",
            &gomod("replace example.test/y v1.0.0 => example.test/yfork v1.0.1\n"),
        ),
    ]);
    let y = fact(&all, "m/go.mod", "example.test/y", 0);
    assert_eq!(value(y, Slot::Build), (None, ValueKind::Unresolved));
    assert!(has_note(y, "go_work_replace_uncertain"));
}

/// A package can be there twice, once under an alias. Each declaration has
/// the value of its own catalog entry.
#[test]
fn an_alias_in_a_catalog_keeps_its_own_value() {
    let (all, _) = facts_of(&[
        (
            "package.json",
            r#"{"name": "a", "dependencies": {"left": "catalog:", "other": "catalog:"}}"#,
        ),
        (
            "pnpm-workspace.yaml",
            "catalog:\n  left: ^1.0.0\n  other: npm:left@^2.0.0\n",
        ),
    ]);
    let mut got: Vec<_> = (0..2)
        .map(|n| value(fact(&all, "package.json", "left", n), Slot::Declared).0)
        .collect();
    got.sort();
    assert_eq!(got, [Some("^1.0.0".to_string()), Some("^2.0.0".into())]);
}

/// The range of `workspace:other@range` is what a consumer gets.
#[test]
fn an_alias_of_a_member_is_rewritten_like_the_member() {
    let version = |spec: &str| {
        let user = format!(r#"{{"name": "u", "version": "1.0.0", "dependencies": {{{spec}}}}}"#);
        let (all, _) = facts_of(&[
            ("package.json", r#"{"workspaces": ["*"]}"#),
            ("u/package.json", &user),
            ("m/package.json", r#"{"name": "left", "version": "1.4.2"}"#),
        ]);
        let f = fact(&all, "u/package.json", "left", 0);
        [Slot::Declared, Slot::Build, Slot::Consumer].map(|s| value(f, s))
    };
    for range in ["*", "^", "~", "^1.0.0"] {
        assert_eq!(
            version(&format!(r#""other": "workspace:left@{range}""#)),
            version(&format!(r#""left": "workspace:{range}""#)),
            "{range}"
        );
    }
}

/// `npm:^1.0.0` is a range of the package itself, in a manifest and in a
/// catalog.
#[test]
fn a_range_after_npm_is_the_version() {
    let (all, _) = facts_of(&[
        (
            "package.json",
            r#"{"name": "a", "dependencies": {"left": "npm:^1.0.0", "right": "catalog:"}}"#,
        ),
        ("pnpm-workspace.yaml", "catalog:\n  right: npm:1.2.3\n"),
    ]);
    let of = |name| value(fact(&all, "package.json", name, 0), Slot::Declared);
    assert_eq!(of("left"), (Some("^1.0.0".into()), ValueKind::Range));
    assert_eq!(of("right"), (Some("1.2.3".into()), ValueKind::Exact));
}

/// `npm:2` is the package `2` and says nothing of its version, in a manifest
/// and in a catalog. A lockfile that has any version of it agrees.
#[test]
fn a_number_after_npm_is_no_version() {
    let any = (Some("*".into()), ValueKind::Range);
    let (all, _) = facts_of(&[
        (
            "package.json",
            r#"{"name": "a", "packageManager": "pnpm@10.28.0",
                "dependencies": {"left": "npm:2", "right": "catalog:"}}"#,
        ),
        ("pnpm-workspace.yaml", "catalog:\n  right: npm:1.1.1\n"),
        (
            "pnpm-lock.yaml",
            "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      left:\n        specifier: npm:2\n        version: '2@7.0.0'\n",
        ),
    ]);
    let left = fact(&all, "package.json", "2", 0);
    assert_eq!(value(left, Slot::Declared), any);
    assert!(!has_note(left, "lock_spec_differs"), "{:?}", left.notes);
    let right = fact(&all, "package.json", "1.1.1", 0);
    assert_eq!(value(right, Slot::Declared), any);
    // Where the tool reads a range, it is one of the package itself.
    let berry = r#"{"packageManager": "yarn@4.19.0", "dependencies": {"left": "npm:2"}}"#;
    let (all, _) = facts_of(&[("package.json", berry)]);
    let left = fact(&all, "package.json", "left", 0);
    let two = (Some("2".into()), ValueKind::Range);
    assert_eq!(value(left, Slot::Declared), two);
    // The version that npm locked is one of that package.
    let npm = r#"{"packageManager": "npm@10.9.9", "dependencies": {"left": "npm:2"}}"#;
    let lock = r#"{"lockfileVersion": 3, "packages": {
        "": {"dependencies": {"left": "npm:2"}},
        "node_modules/left": {"name": "2", "version": "7.0.0"}}}"#;
    let files = [("package.json", npm), ("package-lock.json", lock)];
    let want = (
        Some("7.0.0".into()),
        ValueKind::Exact,
        CheckKind::LockWithinRange,
    );
    assert_eq!(build_of(&files, "2"), want);
}

/// A `packages.lock.json` is one whatever the case of its name, also when its
/// format is not known.
#[test]
fn a_nuget_lockfile_in_another_case_is_read_or_said() {
    let project = r#"<Project Sdk="Microsoft.NET.Sdk"><ItemGroup><PackageReference Include="X" Version="1.0.0"/></ItemGroup></Project>"#;
    let of = |version: u32| {
        let lock = format!(
            r#"{{"version": {version}, "dependencies": {{"net8.0": {{"X": {{"type": "Direct", "requested": "[1.0.0, )", "resolved": "1.2.0"}}}}}}}}"#
        );
        let (all, _) = facts_of(&[("App.csproj", project), ("Packages.Lock.JSON", &lock)]);
        let f = value(fact(&all, "App.csproj", "x", 0), Slot::Build).0;
        let said = "lock_unparsed Packages.Lock.JSON";
        (f, all[0].1.reasons.iter().any(|r| r == said))
    };
    assert_eq!(of(1), (Some("1.2.0".into()), false));
    assert!(of(3).1);
    assert_ne!(of(3).0, Some("1.2.0".into()));
}

/// An override in `pnpm-workspace.yaml` is told like one in `package.json`,
/// by the package that its key names.
#[test]
fn an_override_of_a_pnpm_workspace_is_told() {
    for (key, told) in [
        ("left", true),
        ("left@>1", true),
        ("left@>=1 <3", true),
        ("up@1>left@1", true),
        ("left>other", false),
    ] {
        let yaml = format!("overrides:\n  '{key}': 2.0.0\n");
        let json = format!(r#""pnpm": {{"overrides": {{"{key}": "2.0.0"}}}}, "#);
        for (extra, yaml) in [("", yaml.as_str()), (json.as_str(), "packages: []\n")] {
            let root = format!(r#"{{"name": "a", {extra}"dependencies": {{"left": "^1.0.0"}}}}"#);
            let (all, _) = facts_of(&[("package.json", &root), ("pnpm-workspace.yaml", yaml)]);
            let f = fact(&all, "package.json", "left", 0);
            assert_eq!(has_note(f, "override "), told, "{key} {extra}");
            // With the line that has it.
            let mut hops = f.candidates.iter().flat_map(|c| &c.hops);
            let line = hops.find(|h| h.role == "override").map(|h| h.at.line);
            let want = if extra.is_empty() { 2 } else { 1 };
            assert_eq!(line, told.then_some(Some(want)), "{key} {extra}");
        }
    }
}

/// An override is for the name in the manifest, not for the package behind an
/// alias.
#[test]
fn an_override_is_told_by_the_name_in_the_manifest() {
    for (key, told) in [("left", true), ("real", false)] {
        let root = format!(
            r#"{{"dependencies": {{"left": "npm:real@^1"}}, "overrides": {{"{key}": "npm:real@1.0.0"}}}}"#
        );
        let (all, _) = facts_of(&[("package.json", &root)]);
        let f = fact(&all, "package.json", "real", 0);
        assert_eq!(has_note(f, "override "), told, "{key}");
    }
}

/// The value of the build of the one fact on `name`, and what its check says.
fn build_of(files: &[(&str, &str)], name: &str) -> (Option<String>, ValueKind, CheckKind) {
    let (all, _) = facts_of(files);
    let mut of = all.iter().flat_map(|(_, m)| &m.facts);
    let f = of.find(|f| f.name == name);
    let f = f.unwrap_or_else(|| panic!("no fact {name}"));
    let (v, k) = value(f, Slot::Build);
    (v, k, f.check)
}

const UV_PLACES: &str = r#"version = 1
revision = 3

[[package]]
name = "app"
version = "0.1.0"
source = { editable = "." }
dependencies = [{ name = "left" }, { name = "plain" }, { name = "torch" }]

[[package]]
name = "left"
version = "1.2.0"
source = { git = "https://h.test/o/left?rev=main#0123abc" }
dependencies = [{ name = "deep" }, { name = "tar" }, { name = "wheel-file" }]

[[package]]
name = "deep"
version = "4.17.0"
source = { git = "ssh://git@h.test/o/deep#4567def" }

[[package]]
name = "tar"
version = "2.0"
source = { url = "https://h.test/tar-2.0.tar.gz" }

[[package]]
name = "wheel-file"
version = "3.0"
source = { path = "dist/wheel_file-3.0-py3-none-any.whl" }

[[package]]
name = "plain"
version = "5.0"
source = { registry = "https://pypi.org/simple" }

[[package]]
name = "torch"
version = "2.5.0"
source = { registry = "https://index.h.test/cpu" }
"#;

/// A package that a lockfile takes from a URL or a path says so with its
/// version, and one of a registry, also of another index, is a plain version.
#[test]
fn a_locked_package_carries_its_place() {
    let py = "[project]\nname = \"app\"\ndependencies = [\"left>=1\", \"plain\", \"torch\"]\n\n[tool.uv.sources]\nleft = { git = \"https://h.test/o/left\", rev = \"main\" }\ntorch = { index = \"cpu\" }\n";
    let uv = [("pyproject.toml", py), ("uv.lock", UV_PLACES)];
    let poetry = r#"[[package]]
name = "left"
version = "1.2.0"

[package.source]
type = "git"
url = "https://h.test/o/left"
reference = "main"
resolved_reference = "0123abc"

[[package]]
name = "deep"
version = "4.17.0"

[package.source]
type = "url"
url = "https://h.test/deep.whl"

[[package]]
name = "local-file"
version = "3.0"

[package.source]
type = "file"
url = "dist/local.whl"

[[package]]
name = "plain"
version = "5.0"

[[package]]
name = "torch"
version = "2.5.0"

[package.source]
type = "legacy"
url = "https://index.h.test/cpu"
reference = "cpu"

[metadata]
lock-version = "2.1"
"#;
    let py = "[tool.poetry]\nname = \"app\"\n\n[tool.poetry.dependencies]\nleft = { git = \"https://h.test/o/left\", branch = \"main\" }\nplain = \"^5\"\ntorch = { version = \"^2\", source = \"cpu\" }\n";
    let poetry = [("pyproject.toml", py), ("poetry.lock", poetry)];
    for (files, name, want) in [
        (
            &uv,
            "left",
            "1.2.0 @ git+https://h.test/o/left?rev=main#0123abc",
        ),
        (&uv, "deep", "4.17.0 @ git+ssh://git@h.test/o/deep#4567def"),
        (&uv, "tar", "2.0 @ https://h.test/tar-2.0.tar.gz"),
        (
            &uv,
            "wheel-file",
            "3.0 @ dist/wheel_file-3.0-py3-none-any.whl",
        ),
        (&uv, "plain", "5.0"),
        (&uv, "torch", "2.5.0"),
        (&poetry, "left", "1.2.0 @ git+https://h.test/o/left@0123abc"),
        (&poetry, "deep", "4.17.0 @ https://h.test/deep.whl"),
        (&poetry, "local-file", "3.0 @ dist/local.whl"),
        (&poetry, "plain", "5.0"),
        (&poetry, "torch", "2.5.0"),
    ] {
        let (v, k, check) = build_of(files, name);
        assert_eq!((v.as_deref(), k), (Some(want), ValueKind::Exact), "{name}");
        // It is not compared with what a registry has.
        let range = crate::version::Asked::parse(Ecosystem::Pypi, ">=1").unwrap();
        let bucket = super::serve::bucket(
            "exact",
            v.as_deref(),
            super::serve::Settles::AsStated,
            crate::version::Rules::Ecosystem,
            &range,
        );
        let own = want.contains(" @ ");
        assert_eq!(bucket, if own { "maybe" } else { "inside" }, "{name}");
        if own {
            assert!(matches!(
                check,
                CheckKind::LockUnchecked | CheckKind::LockOnly
            ));
        }
    }
}

/// Without a lockfile the declaration says where uv takes the package from.
#[test]
fn a_uv_source_is_part_of_the_requirement() {
    let of = |sources: &str| {
        let py = format!(
            "[project]\nname = \"app\"\ndependencies = [\"left>=1\"]\n\n[tool.uv.sources]\n{sources}\n"
        );
        let s = crate::snapshot_from_files(&snap(), &[("pyproject.toml", &py)]);
        let rows = s.output.dependencies.iter();
        let mut rows = rows.filter(|d| d.coordinate.name == "left");
        let d = rows.next().unwrap().clone();
        // Another place has a row of its own, which says all of them too.
        for other in rows {
            assert_eq!(other.constraint, d.constraint);
            assert_ne!(other.target, d.target);
        }
        d
    };
    for (sources, raw, reason) in [
        (
            "Left = { git = \"https://h.test/o/left\", tag = \"v1\" }",
            ">=1 @ git+https://h.test/o/left@v1",
            Some("git dependency: https://h.test/o/left"),
        ),
        (
            "left = { url = \"https://h.test/left.whl\" }",
            ">=1 @ https://h.test/left.whl",
            Some("direct URL dependency: https://h.test/left.whl"),
        ),
        // Only on one platform: elsewhere it is the one of the registry.
        (
            "left = { git = \"https://h.test/o/left\", marker = \"sys_platform == 'win32'\" }",
            ">=1 @ git+https://h.test/o/left || >=1",
            Some("git dependency: https://h.test/o/left"),
        ),
        (
            "left = [\n  { index = \"cpu\", marker = \"sys_platform == 'win32'\" },\n  { git = \"https://h.test/o/left\", marker = \"sys_platform != 'win32'\" },\n]",
            ">=1 @ git+https://h.test/o/left || >=1",
            Some("git dependency: https://h.test/o/left"),
        ),
        // One place under two markers is one.
        (
            "left = [\n  { git = \"https://h.test/o/left\", marker = \"sys_platform == 'win32'\" },\n  { git = \"https://h.test/o/left\", marker = \"sys_platform == 'linux'\" },\n]",
            ">=1 @ git+https://h.test/o/left || >=1",
            Some("git dependency: https://h.test/o/left"),
        ),
        // These say nothing of another place.
        ("left = { index = \"cpu\" }", ">=1", None),
        ("other = { git = \"https://h.test/o/left\" }", ">=1", None),
    ] {
        let d = of(sources);
        assert_eq!(d.constraint.as_ref().unwrap().raw, raw, "{sources}");
        assert_eq!(d.constraint.unwrap().parsed, reason.is_none(), "{sources}");
        match (d.target, reason) {
            (Resolution::Pending, None) => {}
            (Resolution::Unresolved { reason: r }, Some(want)) => assert_eq!(r, want),
            (t, _) => panic!("{sources}: {t:?}"),
        }
    }
    // The member is not here, and uv takes it whatever its version is.
    let d = of("left = { workspace = true }");
    assert_eq!(d.constraint.unwrap().raw, ">=1 @ workspace");
    assert_eq!(d.target, Resolution::Pending);
    let d = of("left = { path = \"../left\", editable = true }");
    assert_eq!(d.constraint.unwrap().raw, ">=1 @ ../left");
    assert!(matches!(d.target, Resolution::Unresolved { .. }));
}

/// A workspace hands its sources down to its members, and to no project that
/// is none; a member that names a source itself has its own.
#[test]
fn the_sources_of_a_uv_workspace_are_those_of_its_members() {
    let root = "[project]\nname = \"app\"\n\n[tool.uv.workspace]\nmembers = [\"packages/*\"]\nexclude = [\"packages/out\"]\n\n[tool.uv.sources]\nleft = { git = \"https://h.test/o/left\" }\nnear = { path = \"vendor/near\" }\n";
    let member = "[project]\nname = \"m\"\ndependencies = [\"left>=1\", \"near>=2\"]\n";
    let own = format!("{member}\n[tool.uv.sources]\nleft = {{ index = \"x\" }}\n");
    let s = crate::snapshot_from_files(
        &snap(),
        &[
            ("pyproject.toml", root),
            ("packages/a/pyproject.toml", member),
            ("packages/own/pyproject.toml", &own),
            ("packages/out/pyproject.toml", member),
            ("tools/b/pyproject.toml", member),
            ("vendor/near/pyproject.toml", "[project]\nname = \"near\"\n"),
        ],
    );
    let row = |dir: &str, name: &str| {
        let path = format!("{dir}/pyproject.toml");
        let mut all = s.output.dependencies.iter();
        all.find(|d| d.provenance.path == path && d.coordinate.name == name)
            .unwrap_or_else(|| panic!("{dir} {name}"))
    };
    let raw = |dir: &str| row(dir, "left").constraint.as_ref().unwrap().raw.clone();
    assert_eq!(raw("packages/a"), ">=1 @ git+https://h.test/o/left");
    for dir in ["packages/out", "tools/b"] {
        assert_eq!(raw(dir), ">=1", "{dir}");
    }
    // uv has one `left` for the whole workspace, so that of the other members
    // counts for this one as well.
    let both = ">=1 || >=1 @ git+https://h.test/o/left";
    assert_eq!(raw("packages/own"), both);
    // A project of the snapshot is found.
    let near = row("packages/a", "near");
    assert!(
        matches!(near.target, Resolution::InternalResolved { .. }),
        "{near:?}"
    );
    assert_eq!(near.constraint.as_ref().unwrap().raw, ">=2 @ vendor/near");
}

/// uv takes what is in the folder, whatever version it is: the bound of the
/// requirement holds only where the project says a version that is in it.
#[test]
fn a_bound_on_a_project_of_the_snapshot_is_held_to_its_version() {
    let path = "left = { path = \"libs/left\" }\n";
    let member = "left = { workspace = true }\n\n[tool.uv.workspace]\nmembers = [\"libs/*\"]\n";
    for (bound, version, holds) in [
        ("<2", "version = \"1.5\"", true),
        ("<2", "version = \"3.5\"", false),
        ("<2", "dynamic = [\"version\"]", false),
        ("", "version = \"3.5\"", true),
    ] {
        for (sources, at) in [(path, "libs/left"), (member, "/libs/left")] {
            let app = format!(
                "[project]\nname = \"app\"\ndependencies = [\"left{bound}\"]\n\n[tool.uv.sources]\n{sources}"
            );
            let left = format!("[project]\nname = \"left\"\n{version}\n");
            let files = [
                ("pyproject.toml", app.as_str()),
                ("libs/left/pyproject.toml", &left),
            ];
            let s = crate::snapshot_from_files(&snap(), &files);
            let mut rows = s.output.dependencies.iter();
            let d = rows.next().unwrap();
            assert!(rows.next().is_none());
            assert!(
                matches!(d.target, Resolution::InternalResolved { .. }),
                "{d:?}"
            );
            let raw = d.constraint.as_ref().map(|c| c.raw.clone());
            let want = match (bound.is_empty(), holds) {
                (true, _) => None,
                (_, true) => Some(bound.to_string()),
                _ => Some(format!("{bound} @ {at}")),
            };
            assert_eq!(raw, want, "{version} {sources}");
        }
    }
}

/// Of two locked versions of one package the one that cannot be compared is
/// not left out.
#[test]
fn a_fork_from_git_is_not_left_out_for_the_one_that_fits() {
    let lock = "version = 1\n\n[[package]]\nname = \"left\"\nversion = \"1.0\"\nsource = { registry = \"https://pypi.org/simple\" }\n\n[[package]]\nname = \"left\"\nversion = \"1.2\"\nsource = { git = \"https://h.test/o/left#a\" }\n";
    let py = "[project]\nname = \"app\"\ndependencies = [\"left>=1\"]\n";
    let (v, k, check) = build_of(&[("pyproject.toml", py), ("uv.lock", lock)], "left");
    let want = "1.0 || 1.2 @ git+https://h.test/o/left#a";
    assert_eq!((v.as_deref(), k), (Some(want), ValueKind::Range));
    assert_eq!(check, CheckKind::LockUnchecked);
}

/// Where none is certain to fit, the one from git does not hide another whose
/// version cannot be read.
#[test]
fn a_fork_from_git_does_not_hide_a_version_that_cannot_be_read() {
    let entry = |version: &str, source: &str| {
        format!(
            "[[package]]\nname = \"left\"\nversion = \"{version}\"\nsource = {{ {source} }}\n\n"
        )
    };
    let index = "registry = \"https://pypi.org/simple\"";
    let lock = [
        "version = 1\n\n".to_string(),
        entry("0.5", index),
        entry("1.0-odd!", index),
        entry("1.2", "git = \"https://h.test/o/left#a\""),
    ]
    .concat();
    let py = "[project]\nname = \"app\"\ndependencies = [\"left>=1\"]\n";
    let (v, k, check) = build_of(&[("pyproject.toml", py), ("uv.lock", &lock)], "left");
    let want = "1.0-odd! || 1.2 @ git+https://h.test/o/left#a";
    assert_eq!((v.as_deref(), k), (Some(want), ValueKind::Range));
    assert_eq!(check, CheckKind::LockUnchecked);
}

/// A `replace` counts for an `// indirect` requirement as for a direct one.
#[test]
fn a_replace_counts_for_an_indirect_requirement() {
    let work = "go 1.22\n\nuse ./m\n\nreplace example.test/y => example.test/w v3.0.0\n";
    for (replace, work, want, note) in [
        (
            "replace example.test/y => example.test/z v1.1.0",
            None,
            (Some("example.test/z@v1.1.0"), ValueKind::Exact),
            Some("replaced_by example.test/z"),
        ),
        (
            "replace example.test/y v1.0.0 => example.test/y v1.0.1",
            None,
            (Some("example.test/y@v1.0.1"), ValueKind::Exact),
            Some("replaced_by example.test/y"),
        ),
        (
            "replace example.test/y => ../y",
            None,
            (None, ValueKind::Unresolved),
            Some("replaced_by ../y"),
        ),
        // For another version it says nothing.
        (
            "replace example.test/y v0.9.0 => ../y",
            None,
            (Some("v1.0.0"), ValueKind::Exact),
            None,
        ),
        // The one of a go.work wins.
        (
            "replace example.test/y => ../y",
            Some(work),
            (Some("example.test/w@v3.0.0"), ValueKind::Exact),
            Some("replaced_by example.test/w"),
        ),
        (
            "replace example.test/y v1.0.0 => ../y",
            Some("go 1.22\n\nuse ./m\n"),
            (None, ValueKind::Unresolved),
            Some("go_work_replace_uncertain"),
        ),
    ] {
        let of = |mark: &str| {
            let gomod = format!(
                "module example.test/m\n\ngo 1.22\n\nrequire example.test/y v1.0.0{mark}\n\n{replace}\n"
            );
            let mut files = vec![("m/go.mod", gomod.as_str())];
            files.extend(work.map(|w| ("go.work", w)));
            fact(&facts_of(&files).0, "m/go.mod", "example.test/y", 0).clone()
        };
        let (direct, indirect) = (of(""), of(" // indirect"));
        for (f, role) in [(&direct, Role::Direct), (&indirect, Role::LockOnly)] {
            let (v, k) = value(f, Slot::Build);
            assert_eq!((v.as_deref(), k), want, "{role:?} {replace}");
            assert_eq!(f.role, role);
            match note {
                Some(n) => assert!(has_note(f, n), "{role:?} {replace}: {:?}", f.notes),
                None => assert!(!has_note(f, "replaced_by"), "{role:?} {replace}"),
            }
        }
        if note.is_some() {
            assert_eq!(
                value(&indirect, Slot::Declared),
                value(&direct, Slot::Declared)
            );
        }
    }
}

/// A lockfile in a format that is not known gives no version, and the module
/// says that there is one which was not read.
#[test]
fn a_lockfile_of_an_unknown_format_is_not_read() {
    let py = "[project]\nname = \"app\"\ndependencies = [\"left>=1\"]\n";
    let uv = |head: &str| {
        format!(
            "{head}[[package]]\nname = \"left\"\nversion = \"1.2.0\"\nsource = {{ registry = \"https://pypi.org/simple\" }}\n"
        )
    };
    let poetry = |tail: &str| {
        format!("[[package]]\nname = \"left\"\nversion = \"1.2.0\"\n\n[metadata]\n{tail}")
    };
    let cs = "<Project Sdk=\"Microsoft.NET.Sdk\"><ItemGroup><PackageReference Include=\"Left\" Version=\"1.0.0\" /></ItemGroup></Project>";
    let nuget = |head: &str| {
        format!(
            r#"{{{head}"dependencies": {{"net8.0": {{"Left": {{"type": "Direct", "resolved": "1.2.0"}}}}}}}}"#
        )
    };
    let three = r#"{"version": 3, "net8.0": {"framework": "net8.0", "dependencies": {"Left": {"type": "Direct", "resolved": "1.2.0"}}}}"#;
    for (lock, text, known) in [
        ("uv.lock", uv("version = 1\n\n"), true),
        ("uv.lock", uv("version = 1\nrevision = 99\n\n"), true),
        ("uv.lock", uv("version = 2\n\n"), false),
        ("uv.lock", uv(""), false),
        ("poetry.lock", poetry("content-hash = \"x\"\n"), true),
        ("poetry.lock", poetry("lock-version = \"1.1\"\n"), true),
        ("poetry.lock", poetry("lock-version = \"2.1\"\n"), true),
        ("poetry.lock", poetry("lock-version = \"2.2\"\n"), false),
        ("poetry.lock", poetry("lock-version = \"3.0\"\n"), false),
        ("packages.lock.json", nuget("\"version\": 1, "), true),
        ("packages.lock.json", nuget("\"version\": 2, "), true),
        ("packages.lock.json", nuget("\"version\": 4, "), false),
        ("packages.lock.json", nuget(""), false),
        ("packages.lock.json", three.to_string(), false),
    ] {
        let manifest = match lock {
            "packages.lock.json" => ("App.csproj", cs),
            _ => ("pyproject.toml", py),
        };
        let files = [manifest, (lock, text.as_str())];
        let (all, s) = facts_of(&files);
        let f = fact(&all, manifest.0, "left", 0);
        let of = value(f, Slot::Build).0;
        assert_eq!(of.as_deref() == Some("1.2.0"), known, "{text}: {of:?}");
        assert_eq!(f.check == CheckKind::LockUnparsed, !known, "{text}");
        let unread = format!("lock_unparsed {lock}");
        assert_eq!(all[0].1.reasons == [unread], !known, "{text}");
        let note = |d: &&crate::model::Diagnostic| d.message.contains("format that is not known");
        assert_eq!(
            s.output.diagnostics.iter().any(|d| note(&d)),
            !known,
            "{text}"
        );
    }
}

/// The time goes by the length of the files: twice as much of each takes
/// about twice as long.
#[test]
fn places_and_replaces_are_looked_up_in_linear_time() {
    let time = |n: usize| {
        let names: Vec<String> = (0..n).map(|i| format!("p{i}")).collect();
        let list = |f: &dyn Fn(&String) -> String| names.iter().map(f).collect::<String>();
        let py = format!(
            "[project]\nname = \"app\"\ndependencies = [\n{}]\n\n[tool.uv.sources]\n{}",
            list(&|p| format!("  \"{p}>=1\",\n")),
            list(&|p| format!("{p} = {{ git = \"https://h.test/{p}\" }}\n")),
        );
        let gomod = format!(
            "module m\n\ngo 1.22\n\nrequire (\n{})\n\nreplace (\n{})\n",
            list(&|p| format!("\th.test/{p} v1.0.0 // indirect\n")),
            list(&|p| format!("\th.test/{p} => h.test/x{p} v1.0.0\n")),
        );
        let files = [("pyproject.toml", py.as_str()), ("go.mod", gomod.as_str())];
        let once = || {
            let at = std::time::Instant::now();
            let (all, _) = facts_of(&files);
            assert!(all.iter().map(|(_, m)| m.facts.len()).sum::<usize>() >= 2 * n);
            at.elapsed()
        };
        (0..3).map(|_| once()).min().unwrap()
    };
    let (one, two) = (time(3000), time(6000));
    assert!(two < one * 4, "{one:?}, then {two:?}");
}

/// `===1.0` takes the version with that text. `1.0.0` is the same version by
/// PEP 440 and another text, and the lockfile may have changed the text.
#[test]
fn a_python_text_equality_is_checked_by_the_text() {
    use super::eco::{compare, decl_value};
    let check = |raw: &str, locked: &str| {
        compare(
            Ecosystem::Pypi,
            &decl_value(Ecosystem::Pypi, Some(raw), false),
            locked,
        )
    };
    assert_eq!(check("===1.0", "1.0"), Some(CheckKind::Agree));
    assert_eq!(check("===1.0RC1", "1.0rc1"), Some(CheckKind::Agree));
    assert_eq!(check("===1.0", "1.0.0"), None);
    assert_eq!(check("===1.0", "1.0+cpu"), None);
    assert_eq!(check("===1.0", "1.1"), Some(CheckKind::LockOutsideDeclared));
    assert_eq!(check("==1.0", "1.0.0"), Some(CheckKind::Agree));
}

/// Every requirement repeats the places of its package. What that takes is
/// bounded by the size of the files, and what is not kept is noted.
#[test]
fn the_places_of_many_requirements_are_bounded() {
    let project = |requirements: usize, places: usize, long: usize| {
        let deps: String = (0..requirements)
            .map(|i| format!("\"left>={i}\",\n"))
            .collect();
        let list: Vec<String> = (0..places)
            .map(|i| {
                let name = format!("{i}{}", "x".repeat(long));
                format!("{{ git = \"https://h.test/{name}\", marker = \"m\" }}")
            })
            .collect();
        let list = list.join(", ");
        format!(
            "[project]\nname = \"app\"\ndependencies = [\n{deps}]\n\n[tool.uv.sources]\nleft = [{list}]\n"
        )
    };
    let read = |requirements, places, long| {
        let py = project(requirements, places, long);
        let s = crate::snapshot_from_files(&snap(), &[("pyproject.toml", &py)]);
        let rows = s.output.dependencies;
        let raw = |d: &crate::model::Dependency| d.constraint.as_ref().unwrap().raw.clone();
        let bytes: usize = rows.iter().map(|d| raw(d).len()).sum();
        let place = |d| super::super::python_dotnet::has_place(&raw(d));
        assert!(rows.iter().all(place));
        // None of them is taken for the package of a registry.
        let unresolved = |t: &Resolution| matches!(t, Resolution::Unresolved { .. });
        let from: std::collections::HashSet<Option<u32>> = rows
            .iter()
            .filter(|d| unresolved(&d.target))
            .map(|d| d.provenance.line)
            .collect();
        assert_eq!(
            from.len(),
            requirements,
            "{:?}",
            s.output.diagnostics.iter().next()
        );
        let notes = s.output.diagnostics.iter();
        let noted = notes
            .filter(|d| d.message == crate::model::not_in_full::SOURCES)
            .count();
        (py.len(), bytes, noted)
    };
    let (len, bytes, noted) = read(15_000, 4, 280);
    assert!(bytes < (2 << 20) + 6 * len, "{bytes} of {len}");
    assert_eq!(noted, 1);
    // What people write is all kept.
    assert_eq!(read(500, 2, 60).2, 0);
    // One place more than are kept.
    assert_eq!(read(1, 4, 10).2, 0);
    assert_eq!(read(1, 5, 10).2, 1);
}

/// Two folders of the repository that a package comes from are two targets,
/// although the requirement says the same of both.
#[test]
fn two_folders_of_one_package_are_two_targets() {
    let app = "[project]\nname = \"app\"\ndependencies = [\"left>=1\"]\n\n[tool.uv.sources]\nleft = [\n  { path = \"a\", marker = \"sys_platform == 'win32'\" },\n  { path = \"b\", marker = \"sys_platform != 'win32'\" },\n]\n";
    let left = "[project]\nname = \"left\"\nversion = \"1.0\"\n";
    let files = [
        ("pyproject.toml", app),
        ("a/pyproject.toml", left),
        ("b/pyproject.toml", left),
    ];
    let s = crate::snapshot_from_files(&snap(), &files);
    let folders: std::collections::BTreeSet<&str> = s
        .output
        .dependencies
        .iter()
        .filter_map(|d| match &d.target {
            Resolution::InternalResolved { module } => Some(module.0 as usize),
            _ => None,
        })
        .map(|m| s.output.modules[m].path.as_str())
        .collect();
    assert_eq!(folders, std::collections::BTreeSet::from(["a", "b"]));
}

/// A requirement for versions of Python that the project leaves out has no
/// value, and none is missing in the lockfile.
#[test]
fn what_no_python_installs_is_not_missing_in_a_lockfile() {
    let py = |requires: &str| {
        format!(
            "[project]\nname = \"app\"\nrequires-python = \"{requires}\"\ndependencies = [\"left<2; python_version < '3.10'\", \"right\"]\n"
        )
    };
    let lock = "version = 1\n\n[[package]]\nname = \"right\"\nversion = \"1.0\"\nsource = { registry = \"https://pypi.org/simple\" }\n";
    for (requires, value, check) in [
        (">=3.11", None, CheckKind::NoLock),
        (">=3.9", Some("<2"), CheckKind::LockMissing),
    ] {
        let py = py(requires);
        let found = build_of(&[("pyproject.toml", &py), ("uv.lock", lock)], "left");
        assert_eq!(found.0.as_deref(), value, "{requires}");
        assert_eq!(found.2, check, "{requires}");
    }
}

/// Nor is what only a table of Poetry names, wherever it comes from.
#[test]
fn what_poetry_may_leave_out_is_not_missing_in_a_lockfile() {
    let lock =
        "[[package]]\nname = \"right\"\nversion = \"1.0\"\n\n[metadata]\nlock-version = \"2.1\"\n";
    for entry in ["\"^1\"", "{ git = \"https://h.test/o/left\" }"] {
        for (list, check) in [
            ("[\"right\"]", CheckKind::NoLock),
            ("[]", CheckKind::LockMissing),
        ] {
            let py = format!(
                "[project]\nname = \"app\"\ndependencies = {list}\n\n[tool.poetry.dependencies]\nleft = {entry}\nright = \"*\"\n"
            );
            let found = build_of(&[("pyproject.toml", &py), ("poetry.lock", lock)], "left");
            assert_eq!(found.2, check, "{entry} {list}");
        }
    }
}

/// An override that says what the requirement says changes nothing.
#[test]
fn an_override_that_says_the_same_is_no_other_version() {
    for (said, value) in [(">=1", ">=1"), (">=2", ">=1 || >=2")] {
        let py = format!(
            "[project]\nname = \"app\"\ndependencies = [\"left>=1\"]\n\n[tool.uv]\noverride-dependencies = [\"left{said}\"]\n"
        );
        let (found, ..) = build_of(&[("pyproject.toml", &py)], "left");
        assert_eq!(found.as_deref(), Some(value));
    }
}

/// Several rows of a lockfile that are not certain say it in the same words when
/// these are the same for all of them.
#[test]
fn versions_in_doubt_keep_what_is_said_of_them() {
    let all = ["1.0".to_string(), "2.0".to_string()];
    let of = |rows: [&str; 2]| all_in_doubt(&all, rows.into_iter());
    assert_eq!(
        of(["1.0; uv version decides", "2.0; uv version decides"]),
        "1.0 || 2.0; uv version decides"
    );
    assert_eq!(
        of(["1.0; uv version decides", "2.0; or none"]),
        "1.0 || 2.0; or none"
    );
    assert_eq!(
        of(["1.0; Poetry version decides", "2.0; or none"]),
        "1.0 || 2.0; or none"
    );
}

/// A declaration that can get a version from git for certain, or one that only
/// some versions of uv install, has both as its value. When neither is certain it
/// has none.
#[test]
fn a_version_in_doubt_beside_a_certain_one_takes_nothing_from_it() {
    const BY_UV: &str =
        "sys_platform == 'darwin' and platform_release >= '9' and platform_release < '20'";
    const PYPI: &str = "registry = \"https://pypi.org/simple\"";
    const GIT: &str = "git = \"https://h.test/o/left?rev=main#0123abc\"";
    let entry = |name: &str, version: &str, source: &str, more: &str| {
        format!(
            "[[package]]\nname = \"{name}\"\nversion = \"{version}\"\nsource = {{ {source} }}\n{more}\n"
        )
    };
    let of = |on: &str| {
        let need = |version: &str, source: &str, on: &str| {
            format!(
                "{{ name = \"left\", version = \"{version}\", source = {{ {source} }}, marker = \"{on}\" }}"
            )
        };
        let old = need("1.0", GIT, &format!("python_full_version < '3.12'{on}"));
        let new = format!("python_full_version >= '3.12' and {BY_UV}");
        let needs = format!("dependencies = [{old}, {}]\n", need("2.0", PYPI, &new));
        let lock = "version = 1\nrequires-python = \">=3.11\"\n\n".to_string()
            + &entry("app", "0", "virtual = \".\"", &needs)
            + &entry("left", "1.0", GIT, "")
            + &entry("left", "2.0", PYPI, "");
        let py = "[project]\nname = \"app\"\nversion = \"0\"\nrequires-python = \">=3.11\"\ndependencies = [\"left\"]\n";
        build_of(&[("pyproject.toml", py), ("uv.lock", &lock)], "left").0
    };
    let both = of("");
    assert!(
        both.as_deref()
            .is_some_and(|v| v.contains("1.0 @ git+") && v.contains("2.0")),
        "{both:?}"
    );
    assert_eq!(of(&format!(" and {BY_UV}")), None);
}
