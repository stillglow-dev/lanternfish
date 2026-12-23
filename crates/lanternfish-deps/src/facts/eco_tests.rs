//! Fixtures for the lockfile-ecosystem facts (design build-facts §2.3–§2.7,
//! §9a, §9c), run through the real parsers.

use super::agreement::snapshot_report;
use super::eco::resolve_snapshot;
use super::{CheckKind, Fact, ModuleFacts, Role, Slot, ValueKind};
use crate::model::{Ecosystem, SnapshotId};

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
