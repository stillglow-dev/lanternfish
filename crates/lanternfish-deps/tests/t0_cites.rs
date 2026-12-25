//! Every fact in the T0 graph cites the line that names it.
//!
//! Builds the T0 graph in memory from `$LANTERNFISH_DATA/manifests/T0.json`
//! (static parsing of the pinned trees through the hardened git reader; no
//! build tool runs), audits every publication, dependency and module row
//! with [`lanternfish_deps::audit`], and fails on any row outside the
//! exceptions below. Skips, saying why, when the T0 manifest or its mirrors
//! are not on this machine.
//!
//! Exceptions (each one is a fact no single line of the cited file names):
//!
//! 1. **Unnamed modules** (`unnamed`): an aggregator, workspace root or
//!    requirements file with no name (`go.work`, a `package.json` with no
//!    `"name"`, `requirements.txt`). Nothing declares them but the file.
//! 2. **NuGet ids that are the file stem** (`no-line` module or
//!    publication): MSBuild uses the project file's name when no
//!    PackageId / AssemblyName is set; asserted below.
//! 3. **Gradle project references through a template** (`dependency`,
//!    `name-not-on-line`, the line holds `$`): `project(":$coreModule")` is
//!    the declaring line, but the name is a build-logic constant.
//! 4. **A Gradle project no settings line names** (`no-line` module or
//!    publication): a build with no settings file, whose name is its
//!    directory (kotlinx.coroutines `buildSrc`, fmt `support`), and ktor's
//!    `ktor-client-tracing` projects, which a custom settings DSL includes
//!    without spelling their names. At most 5 on T0 (TODO in
//!    `jvm/gradle.rs`).
//! 5. **Packages of the .NET SDK** (`no-line` dependency whose source is
//!    `sdk` or `sdk-baseline`): the SDK adds them, and no file writes them.
//!
//! Gradle modules cite the settings line that names them and Python modules
//! the file that names them (`module.cite_path`), so neither is an
//! exception.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use lanternfish_core::layout::DataLayout;
use lanternfish_core::{HashAlgo, Manifest, RefEntry, RepoEntry};
use lanternfish_deps::audit::{self, Failure, Kind};
use lanternfish_deps::model::is_of_sdk;
use lanternfish_deps::{EcosystemParser, Limits, resolve, store};

fn manifest() -> Option<Manifest> {
    let path: PathBuf = DataLayout::from_env()
        .root()
        .join("manifests")
        .join("T0.json");
    if !path.is_file() {
        eprintln!("skip: no T0 manifest at {}", path.display());
        return None;
    }
    let m = Manifest::load(&path).expect("load T0 manifest");
    if let Some(r) = m.repos.iter().find(|r| !r.mirror_path.is_dir()) {
        eprintln!("skip: mirror for {} is missing", r.repo_id);
        return None;
    }
    Some(m)
}

fn stem(path: &str) -> &str {
    let file = path.rsplit('/').next().unwrap_or(path);
    file.rsplit_once('.').map_or(file, |(s, _)| s)
}

/// The exception a failing row falls under, if any.
fn exception(f: &Failure) -> Option<&'static str> {
    let path = f.cite.split_once(':').map_or("", |(_, p)| p);
    let path = path.split_once("#L").map_or(path, |(p, _)| p);
    match (f.table.as_str(), f.build_system.as_str(), f.kind) {
        ("module", _, Kind::Unnamed) => Some("unnamed module"),
        ("module" | "publication", "msbuild", Kind::NoLine)
            if f.name.eq_ignore_ascii_case(stem(path)) =>
        {
            Some("nuget id is the file stem")
        }
        ("dependency", "gradle", Kind::NameNotOnLine)
            if f.text.as_deref().is_some_and(|t| t.contains('$')) =>
        {
            Some("gradle template reference")
        }
        ("dependency", "msbuild", Kind::NoLine) if f.source.as_deref().is_some_and(is_of_sdk) => {
            Some("package of the .NET SDK")
        }
        ("module" | "publication", "gradle", Kind::NoLine) => {
            Some("gradle project no settings line names")
        }
        _ => None,
    }
}

fn graph(m: &Manifest) -> rusqlite::Connection {
    let owned = lanternfish_deps::default_parsers();
    let parsers: Vec<&dyn EcosystemParser> = owned.iter().map(|p| p.as_ref()).collect();
    let mut corpus = lanternfish_deps::extract_corpus(m, &[], &parsers, &Limits::DEFAULT, |_| {})
        .expect("extract");
    let resolved = resolve::resolve(&mut corpus);
    let mut conn = rusqlite::Connection::open_in_memory().expect("sqlite");
    store::write_conn(&mut conn, &corpus, &resolved, &[("tier", m.tier.clone())])
        .expect("write graph");
    conn
}

#[test]
fn every_t0_fact_cites_a_line_that_names_it() {
    let Some(m) = manifest() else { return };
    let conn = graph(&m);
    let a = audit::audit(&conn, &m).expect("audit");
    eprintln!("{}", a.markdown());

    let mut counts = std::collections::BTreeMap::<&str, usize>::new();
    let mut unexplained = Vec::new();
    for f in &a.failures {
        match exception(f) {
            Some(e) => *counts.entry(e).or_default() += 1,
            None => unexplained.push(f),
        }
    }
    eprintln!("exceptions: {counts:?}");
    assert!(
        unexplained.is_empty(),
        "{} rows cite no line that names them:\n{}",
        unexplained.len(),
        unexplained
            .iter()
            .take(40)
            .map(|f| format!(
                "  {} {}/{} {} [{}] {:?}",
                f.kind.as_str(),
                f.table,
                f.build_system,
                f.cite,
                f.name,
                f.text
            ))
            .collect::<Vec<_>>()
            .join("\n")
    );
    // The open cases stay rare: a regression that drops lines shows up here
    // even when it falls under an exception's shape.
    let n = |k: &str| counts.get(k).copied().unwrap_or(0);
    assert!(
        n("gradle project no settings line names") <= 5,
        "{counts:?}"
    );
    assert!(n("gradle template reference") <= 68, "{counts:?}");
    // The graph really was built (a skipped or empty build is not a pass).
    assert!(a.total() > 12_000, "T0 shrank: {} rows", a.total());
}

struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git(dir: &Path, args: &[&str], input: &str) -> String {
    let mut child = Command::new("git")
        .args(args)
        .env("GIT_DIR", dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A manifest with one repository that has `files`.
fn made_up(files: &[(String, String)]) -> (Dir, Manifest) {
    let dir = Dir(std::env::temp_dir().join(format!("lf-t0-cites-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&dir.0);
    std::fs::create_dir_all(&dir.0).unwrap();
    git(&dir.0, &["init", "-q", "--bare"], "");
    let mut stream =
        "commit refs/heads/main\ncommitter t <t@example.test> 0 +0000\ndata 0\n".to_string();
    for (path, text) in files {
        stream += &format!("M 100644 inline {path}\ndata {}\n{text}\n", text.len());
    }
    git(&dir.0, &["fast-import", "--quiet"], &stream);
    let of = |what: &str| git(&dir.0, &["rev-parse", what], "");
    let main = RefEntry {
        name: "refs/heads/main".into(),
        commit: of("main"),
        root_tree: of("main^{tree}"),
    };
    let entry = RepoEntry {
        repo_id: "h/app".into(),
        host: "h".into(),
        clone_url: "https://h/app.git".into(),
        mirror_path: dir.0.clone(),
        hash_algo: HashAlgo::Sha1,
        default_branch: main.name.clone(),
        refs: vec![main],
    };
    let m = Manifest {
        format_version: 1,
        tier: "made-up".into(),
        repos: vec![entry],
    };
    (dir, m)
}

/// The rule of [`every_t0_fact_cites_a_line_that_names_it`] on projects with
/// every kind of package that the .NET SDK adds.
#[test]
fn only_what_the_sdk_adds_has_no_line() {
    let project = |sdk: &str, props: &str, items: &str| {
        format!(
            "<Project Sdk=\"{sdk}\">\n<PropertyGroup>\n{props}\n</PropertyGroup>\n<ItemGroup>\n{items}\n</ItemGroup>\n</Project>\n"
        )
    };
    let tfm = |t: &str| format!("<TargetFramework>{t}</TargetFramework>");
    const SDK: &str = "Microsoft.NET.Sdk";
    const WASM: &str = "Microsoft.NET.Sdk.BlazorWebAssembly";
    let baseline = "<PackageId>Me</PackageId><EnablePackageValidation>true</EnablePackageValidation><PackageValidationBaselineVersion>1.0.0</PackageValidationBaselineVersion>";
    // The project, what the SDK adds to it, and whether that is a reference.
    let kinds = [
        (
            "std.csproj",
            SDK,
            tfm("netstandard2.0"),
            "netstandard.library",
        ),
        (
            "core.csproj",
            SDK,
            tfm("netcoreapp2.1"),
            "microsoft.netcore.app",
        ),
        (
            "net.csproj",
            SDK,
            tfm("net472"),
            "microsoft.netframework.referenceassemblies",
        ),
        (
            "trim.csproj",
            SDK,
            tfm("net10.0") + "<IsTrimmable>true</IsTrimmable>",
            "microsoft.net.illink.tasks",
        ),
        (
            "old.csproj",
            SDK,
            tfm("net6.0") + "<IsTrimmable>true</IsTrimmable>",
            "microsoft.net.illink.analyzers",
        ),
        (
            "aot.csproj",
            SDK,
            tfm("net10.0") + "<PublishAot>true</PublishAot>",
            "microsoft.dotnet.ilcompiler",
        ),
        ("f.fsproj", SDK, tfm("net10.0"), "fsharp.core"),
        ("tuple.fsproj", SDK, tfm("net461"), "system.valuetuple"),
        (
            "web.csproj",
            "Microsoft.NET.Sdk.Web",
            tfm("net10.0"),
            "microsoft.aspnetcore.app.internal.assets",
        ),
        (
            "pack.csproj",
            WASM,
            tfm("net10.0"),
            "microsoft.net.sdk.webassembly.pack",
        ),
        (
            "mono.csproj",
            WASM,
            tfm("net10.0"),
            "microsoft.netcore.app.runtime.mono.browser-wasm",
        ),
        (
            "wasm5.csproj",
            WASM,
            tfm("net5.0"),
            "microsoft.netcore.app.runtime.browser-wasm",
        ),
        (
            "reload.csproj",
            WASM,
            tfm("net10.0"),
            "microsoft.dotnet.hotreload.webassembly.browser",
        ),
        (
            "win.csproj",
            SDK,
            tfm("net8.0-windows10.0.19041.0"),
            "microsoft.windows.sdk.net.ref",
        ),
        (
            "roslyn.csproj",
            SDK,
            tfm("net10.0")
                + "<BuildWithNetFrameworkHostedCompiler>true</BuildWithNetFrameworkHostedCompiler>",
            "microsoft.net.sdk.compilers.toolset",
        ),
        (
            "test.csproj",
            "MSTest.Sdk/3.8.3",
            tfm("net9.0"),
            "mstest.testframework",
        ),
        ("base.csproj", SDK, tfm("net10.0") + baseline, "me"),
    ];
    let own = "<PackageReference Include=\"Left\" Version=\"1.0.0\" />\n<PackageDownload Include=\"Down\" Version=\"[1.0.0]\" />";
    let mut files: Vec<(String, String)> = kinds
        .iter()
        .map(|(file, sdk, props, _)| {
            let dir = file.replace('.', "_");
            (format!("{dir}/{file}"), project(sdk, props, own))
        })
        .collect();
    files.push(("web_csproj/Home.razor".into(), "<p/>".into()));
    let (_dir, m) = made_up(&files);
    let conn = graph(&m);
    let unexplained = |conn: &rusqlite::Connection| -> Vec<String> {
        let a = audit::audit(conn, &m).expect("audit");
        let bad = a.failures.iter().filter(|f| exception(f).is_none());
        bad.map(|f| f.name.clone()).collect()
    };
    assert_eq!(unexplained(&conn), [""; 0]);

    let source = |path: &str, name: &str| -> Vec<(String, Option<u32>)> {
        let mut st = conn
            .prepare("SELECT source, line FROM dependency WHERE path LIKE '%/' || ?1 AND name = ?2")
            .unwrap();
        let rows = st.query_map([path, name], |r| Ok((r.get(0)?, r.get(1)?)));
        rows.unwrap().collect::<Result<_, _>>().unwrap()
    };
    for (file, _, _, name) in &kinds {
        let of = if *name == "me" { "sdk-baseline" } else { "sdk" };
        assert_eq!(source(file, name), [(of.to_string(), None)], "{file}");
        for name in ["left", "down"] {
            let rows = source(file, name);
            assert!(
                rows.len() == 1 && rows[0].0 == "declared",
                "{file} {rows:?}"
            );
            assert!(rows[0].1.is_some(), "{file} {name}");
        }
    }

    // Any other row without a line fails: one that a file declares, and one of
    // the SDK that is stored as if a file did.
    for (set, bad) in [
        (
            "UPDATE dependency SET line = NULL WHERE name = 'left' AND path LIKE 'aot%'",
            "left (raw Left)",
        ),
        (
            "UPDATE dependency SET source = 'declared' WHERE name = 'fsharp.core' AND path LIKE 'f_%'",
            "fsharp.core (raw FSharp.Core)",
        ),
    ] {
        let conn = graph(&m);
        assert_eq!(conn.execute(set, []).unwrap(), 1, "{set}");
        assert_eq!(unexplained(&conn), [bad], "{set}");
    }
}
