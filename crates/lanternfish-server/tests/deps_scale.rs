//! How long the dependency tools take over many modules, by hand:
//!
//! ```text
//! cargo test --release -p lanternfish-server --test deps_scale -- --ignored --nocapture
//! ```
//!
//! `LF_SCALE` gives other sizes than the default (`600,1200,3000,6000`).
//! The steps of the same walks are counted in the unit tests of
//! `lanternfish_deps::facts`, which run every time.

#[path = "support/fixture_dir.rs"]
mod fixture_dir;

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fixture_dir::fixture_dir;
use lanternfish_core::{Engine, HashAlgo, Manifest, RefEntry, RepoEntry};
use lanternfish_deps::{EcosystemParser, ExtractCache, Limits};
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::CancelToken;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::deps::DepsDb;
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::RefSetVisibility;
use serde_json::json;

/// `(repository, path, content)`.
type File = (usize, String, String);

/// The POM `name` whose parent is no file beside it.
fn pom(name: &str, parent: Option<&str>) -> String {
    let id = |n: &str| {
        format!("<groupId>org.up</groupId><artifactId>{n}</artifactId><version>1</version>")
    };
    let own = match parent {
        Some(p) => format!(
            "<parent>{}<relativePath/></parent><artifactId>{name}</artifactId>",
            id(p)
        ),
        None => id(name),
    };
    format!("<project>{own}<packaging>pom</packaging></project>")
}

/// Chains of `len` parents, each in another repository than the one below.
fn chains(from: usize, to: usize, len: usize, repos: usize) -> Vec<File> {
    (from..to)
        .map(|i| {
            let up = (i % len + 1 < len && i + 1 < to).then(|| format!("m{}", i + 1));
            let text = pom(&format!("m{i}"), up.as_deref());
            (i % repos, format!("m{i}/pom.xml"), text)
        })
        .collect()
}

/// One parent of all.
fn star(from: usize, to: usize) -> Vec<File> {
    let child = |i| {
        let text = pom(&format!("m{i}"), Some("hub"));
        (0, format!("m{i}/pom.xml"), text)
    };
    let hub = (1, "pom.xml".to_string(), pom("hub", None));
    (from..to).map(child).chain([hub]).collect()
}

/// Python projects in folders of one repository.
fn python(n: usize) -> Vec<File> {
    (0..n)
        .map(|i| {
            let text = format!(
                "[project]\nname = \"m{i}\"\nversion = \"1\"\ndependencies = [\"left>=1\"]\n"
            );
            (0, format!("g{}/m{i}/pyproject.toml", i % 50), text)
        })
        .collect()
}

fn repo(root: &Path, id: usize, files: &[File]) -> RepoEntry {
    let dir = root.join(format!("r{id}.git"));
    let run = |args: &[&str], input: &[u8]| {
        let mut child = Command::new("git")
            .args(args)
            .env("GIT_DIR", &dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    run(&["init", "-q", "--bare"], b"");
    let mut stream = String::from(
        "commit refs/heads/main\ncommitter t <t@example.test> 1767225600 +0000\ndata 1\nm\n",
    );
    for (_, path, text) in files.iter().filter(|f| f.0 == id) {
        write!(
            stream,
            "M 100644 inline {path}\ndata {}\n{text}\n",
            text.len()
        )
        .unwrap();
    }
    run(&["fast-import", "--quiet"], stream.as_bytes());
    RepoEntry {
        repo_id: format!("w/r{id}"),
        host: "h".into(),
        clone_url: format!("https://h.invalid/r{id}.git"),
        mirror_path: dir.clone(),
        hash_algo: HashAlgo::default(),
        default_branch: "refs/heads/main".into(),
        refs: vec![RefEntry {
            commit: run(&["rev-parse", "refs/heads/main"], b""),
            root_tree: run(&["rev-parse", "refs/heads/main^{tree}"], b""),
            name: "refs/heads/main".into(),
        }],
    }
}

/// How long every dependency tool takes over `files`: the fastest of three
/// calls, as the machine may be busy.
fn times(files: &[File], package: &str) -> Vec<(String, Duration)> {
    let dir = fixture_dir();
    let repos = files.iter().map(|f| f.0).max().unwrap() + 1;
    let mut repos: Vec<RepoEntry> = (0..repos).map(|i| repo(&dir, i, files)).collect();
    repos.sort_by(|a, b| a.repo_id.cmp(&b.repo_id));
    let m = Manifest {
        format_version: 1,
        tier: "scale".into(),
        repos,
    };
    let index = dir.join("index");
    std::fs::create_dir_all(&index).unwrap();
    SpikeEngine::legacy_d2().index(&m, &index).unwrap();
    let owned = lanternfish_deps::default_parsers();
    let parsers: Vec<&dyn EcosystemParser> = owned.iter().map(|p| p.as_ref()).collect();
    let mut cache = ExtractCache::default();
    let limits = Limits::DEFAULT;
    let mut corpus =
        lanternfish_deps::extract_corpus_with(&m, &[], &parsers, &limits, Some(&mut cache), |_| {})
            .unwrap();
    let resolved = lanternfish_deps::resolve::resolve(&mut corpus);
    let graph = dir.join("graph.db");
    lanternfish_deps::store::write_with(&graph, &corpus, &resolved, &[], None).unwrap();
    let now = ManualClock::fixed().now();
    let vis = RefSetVisibility::from_rules([("u", &["w/*"][..])], now).unwrap();
    let core = Core::with_config(
        Arc::new(StaticSource::new(Arc::new(
            SpikeSnapshot::open(&m, &index, 1).unwrap(),
        ))),
        Arc::new(vis),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::new(Arm::Full, Some(DepsDb::open(&graph).unwrap())).unwrap(),
            ..Default::default()
        },
    );
    let r = "w/r0";
    let claim = json!({"kind": "depends_on", "repo": r, "subject": {"coordinate": package}});
    let mut out = Vec::new();
    for all in [false, true] {
        for (tool, mut args) in [
            ("lf_deps_dependents", json!({"coordinate": package})),
            ("lf_deps_dependencies", json!({"repo": r})),
            ("lf_deps_publishes", json!({"repo": r})),
            ("lf_deps_resolve", json!({"coordinate": package})),
            ("lf_deps_impact", json!({"repo": r})),
            ("lf_deps_build_facts", json!({"repo": r})),
            ("lf_deps_resolved_versions", json!({"coordinate": package})),
            ("verify_claims", json!({"claims": [claim.clone()]})),
        ] {
            let key = match tool {
                "lf_deps_build_facts" | "lf_deps_resolved_versions" => "include_lock_only",
                "lf_deps_resolve" | "verify_claims" => "",
                _ => "include_transitive",
            };
            if !key.is_empty() {
                args[key] = json!(all);
            }
            let call = |_| {
                let start = Instant::now();
                let user = Principal::user("u");
                let a = tools::call(&core, &user, tool, &args, CancelToken::new());
                let took = start.elapsed();
                assert!(a.is_ok(), "{tool}: {:?}", a.err().map(|e| e.to_json()));
                took
            };
            let took = (0..3).map(call).min().unwrap();
            out.push((format!("{tool}{}", if all { " (all)" } else { "" }), took));
        }
    }
    out
}

#[test]
#[ignore = "measures time, in a release build"]
fn every_dependency_tool_over_many_modules() {
    let sizes = std::env::var("LF_SCALE").unwrap_or_else(|_| "600,1200,3000,6000".into());
    let mut slow = Vec::new();
    for n in sizes.split(',').map(|n| n.parse::<usize>().unwrap()) {
        let mix = || {
            let mut files = chains(0, n / 3, 10, 7);
            files.extend(chains(n / 3, 2 * n / 3, 100, 7));
            files.extend(star(2 * n / 3, n));
            files
        };
        for (name, files, package) in [
            ("chains", chains(0, n, 100, 2), "maven:org.up:m1"),
            ("star", star(0, n), "maven:org.up:hub"),
            ("mix", mix(), "maven:org.up:m1"),
            ("python", python(n), "pypi:left"),
        ] {
            let mut all = times(&files, package);
            all.sort_by_key(|t| std::cmp::Reverse(t.1));
            let ms = |t: &Duration| t.as_secs_f64() * 1000.0;
            let top: Vec<String> = all
                .iter()
                .take(4)
                .map(|(tool, t)| format!("{tool} {:.0} ms", ms(t)))
                .collect();
            println!("{name:7} {n:5}: {}", top.join(", "));
            slow.extend(
                all.into_iter()
                    .filter(|t| t.1 > Duration::from_secs(1))
                    .map(|t| format!("{name} {n} {}", t.0)),
            );
        }
    }
    assert!(slow.is_empty(), "over 1 s: {slow:?}");
}
