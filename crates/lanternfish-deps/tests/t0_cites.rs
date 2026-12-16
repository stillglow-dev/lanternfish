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
//!
//! Gradle modules cite the settings line that names them and Python modules
//! the file that names them (`module.cite_path`), so neither is an
//! exception.

use std::path::PathBuf;

use lanternfish_core::Manifest;
use lanternfish_core::layout::DataLayout;
use lanternfish_deps::audit::{self, Failure, Kind};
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
        ("module" | "publication", "gradle", Kind::NoLine) => {
            Some("gradle project no settings line names")
        }
        _ => None,
    }
}

#[test]
fn every_t0_fact_cites_a_line_that_names_it() {
    let Some(m) = manifest() else { return };
    let owned = lanternfish_deps::default_parsers();
    let parsers: Vec<&dyn EcosystemParser> = owned.iter().map(|p| p.as_ref()).collect();
    let mut corpus = lanternfish_deps::extract_corpus(&m, &[], &parsers, &Limits::DEFAULT, |_| {})
        .expect("extract T0");
    let resolved = resolve::resolve(&mut corpus);
    let mut conn = rusqlite::Connection::open_in_memory().expect("sqlite");
    store::write_conn(&mut conn, &corpus, &resolved, &[("tier", "T0".into())])
        .expect("write graph");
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
