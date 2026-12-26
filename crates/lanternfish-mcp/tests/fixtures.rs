//! End-to-end checks on the fixture corpus: scoped search returns exactly
//! the golden truth (zero false negatives, zero extras) under every scope
//! shape the server builds, and the protocol surface hides the deps tools
//! when they are off.

use std::collections::BTreeSet;
use std::time::Duration;

use lanternfish_core::{Engine, HitKey, Manifest, fixtures};
use lanternfish_index::SpikeEngine;
use lanternfish_mcp::Server;
use lanternfish_mcp::scope::Scope;
use lanternfish_mcp::search::{self, Mode, Partial, Request};
use regex::Regex;
use serde_json::{Value, json};

struct Fx {
    _dir: tempfile::TempDir,
    manifest: Manifest,
    manifest_path: std::path::PathBuf,
    index_dir: std::path::PathBuf,
}

fn setup() -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let manifest = fixtures::build(&dir.path().join("fx")).unwrap();
    let manifest_path = dir.path().join("fx/fixtures.manifest.json");
    let index_dir = dir.path().join("index");
    std::fs::create_dir_all(&index_dir).unwrap();
    SpikeEngine::legacy_d2()
        .index(&manifest, &index_dir)
        .unwrap();
    Fx {
        _dir: dir,
        manifest,
        manifest_path,
        index_dir,
    }
}

fn req(case: &fixtures::GoldenCase, scope: &str, k: usize) -> Request {
    Request {
        pattern: case.query.pattern.clone(),
        regex: case.query.is_regex,
        case_sensitive: case.query.case_sensitive,
        scope: Scope::parse(scope).unwrap(),
        mode: Mode::Matches,
        k,
        lines_per_file: usize::MAX,
        budget: Duration::from_secs(60),
    }
}

fn keys(r: &search::Response) -> BTreeSet<HitKey> {
    r.files
        .iter()
        .flat_map(|f| {
            f.lines.iter().map(|(n, _)| HitKey {
                repo: f.repo.clone(),
                ref_name: f.ref_name.clone(),
                path: f.path.clone(),
                line_number: *n,
            })
        })
        .collect()
}

fn repo_scope(case: &fixtures::GoldenCase) -> String {
    match &case.query.filters.repo {
        None => String::new(),
        Some(rs) => rs
            .iter()
            .map(|r| format!("repo:^{}$", regex::escape(r)))
            .collect::<Vec<_>>()
            .join(" "),
    }
}

#[test]
fn scoped_search_matches_golden_truth() {
    let fx = setup();
    let snap = lanternfish_index::Snapshot::open(
        &fx.index_dir,
        Some(&lanternfish_index::manifest_fingerprint(&fx.manifest)),
    )
    .unwrap();
    check_golden(snap.as_generation(), &fx.manifest);
}

/// Every golden case under every scope shape: exactly the truth.
fn check_golden(index: &lanternfish_index::generation::Generation, manifest: &Manifest) {
    let path_re = Regex::new(r"\.(txt|md)$").unwrap();
    let mut checked = 0;
    for case in fixtures::golden().unwrap() {
        let truth: BTreeSet<HitKey> = case.expected.iter().cloned().collect();
        let repos = repo_scope(&case);
        if case.query.filters.repo.as_ref().is_some_and(|r| {
            !r.iter()
                .any(|id| manifest.repos.iter().any(|m| &m.repo_id == id))
        }) {
            continue; // a filter naming no fixture repo is an error here by design
        }
        // Every ref.
        let r = search::run(
            index,
            manifest,
            &req(&case, &format!("{repos} branch:*"), usize::MAX),
        )
        .unwrap();
        assert!(r.partial.is_none(), "{}", case.query.id);
        assert_eq!(keys(&r), truth, "{} all refs", case.query.id);
        // Default branch only (the server default).
        let want: BTreeSet<HitKey> = truth
            .iter()
            .filter(|h| manifest.repo(&h.repo).unwrap().default_branch == h.ref_name)
            .cloned()
            .collect();
        let r = search::run(index, manifest, &req(&case, &repos, usize::MAX)).unwrap();
        assert_eq!(keys(&r), want, "{} default branch", case.query.id);
        // A file: and a -file: scope, applied before k.
        let want: BTreeSet<HitKey> = truth
            .iter()
            .filter(|h| path_re.is_match(&h.path))
            .cloned()
            .collect();
        let r = search::run(
            index,
            manifest,
            &req(
                &case,
                &format!("{repos} branch:* file:\\.(txt|md)$"),
                usize::MAX,
            ),
        )
        .unwrap();
        assert_eq!(keys(&r), want, "{} file:", case.query.id);
        let want: BTreeSet<HitKey> = truth
            .iter()
            .filter(|h| !path_re.is_match(&h.path))
            .cloned()
            .collect();
        let r = search::run(
            index,
            manifest,
            &req(
                &case,
                &format!("{repos} branch:* -file:\\.(txt|md)$"),
                usize::MAX,
            ),
        )
        .unwrap();
        assert_eq!(keys(&r), want, "{} -file:", case.query.id);
        // Top-k: exactly min(k, groups) groups, each complete, and a
        // KLimit flag iff more matched.
        let groups: BTreeSet<_> = truth.iter().map(HitKey::group).collect();
        let r = search::run(
            index,
            manifest,
            &req(&case, &format!("{repos} branch:*"), 1),
        )
        .unwrap();
        assert_eq!(r.files.len(), groups.len().min(1), "{}", case.query.id);
        assert_eq!(
            r.partial == Some(Partial::KLimit),
            groups.len() > 1,
            "{}",
            case.query.id
        );
        for k in keys(&r) {
            assert!(truth.contains(&k), "{} top-k extra {k:?}", case.query.id);
        }
        for f in &r.files {
            assert_eq!(
                f.match_count,
                truth
                    .iter()
                    .filter(|h| h.path == f.path && h.repo == f.repo && h.ref_name == f.ref_name)
                    .count()
            );
        }
        checked += 1;
    }
    assert!(checked >= 20, "only {checked} golden cases checked");
}

/// A changed fixture manifest: one ref moved to another ref's commit (adds
/// and tombstones), one ref deleted.
fn changed(m: &Manifest) -> Manifest {
    let mut m2 = m.clone();
    let repo = m2
        .repos
        .iter_mut()
        .find(|r| r.refs.len() >= 3)
        .expect("a fixture repo with three refs");
    let (commit, tree) = (repo.refs[0].commit.clone(), repo.refs[0].root_tree.clone());
    let moved = repo
        .refs
        .iter()
        .position(|r| r.commit != commit && r.name != repo.default_branch)
        .expect("a non-default ref at another commit");
    repo.refs[moved].commit = commit;
    repo.refs[moved].root_tree = tree;
    let dropped = repo
        .refs
        .iter()
        .rposition(|r| r.name != repo.default_branch && r.name != repo.refs[moved].name)
        .expect("a second non-default ref");
    repo.refs.remove(dropped);
    m2.validate().unwrap();
    m2
}

/// A snapshot with an overlay is served (no refusal, no compaction
/// needed), and its scoped search is exactly the golden truth: a base
/// built from a changed manifest, updated to the fixture manifest, so the
/// fixture refs are derived (tombstones and adds) or re-added.
#[test]
fn snapshots_with_an_overlay_serve_the_golden_truth() {
    let fx = setup();
    let m2 = changed(&fx.manifest);
    let dir = fx.index_dir.with_file_name("overlay-index");
    std::fs::create_dir_all(&dir).unwrap();
    let mut e = SpikeEngine::legacy_d2();
    e.index(&m2, &dir).unwrap();
    e.update(&fx.manifest, &dir).unwrap();
    let snap = lanternfish_index::Snapshot::open(
        &dir,
        Some(&lanternfish_index::manifest_fingerprint(&fx.manifest)),
    )
    .unwrap();
    let data = snap.overlay_data().expect("the update wrote no overlay");
    assert!(
        data.refs.iter().any(|r| matches!(
            r.source,
            lanternfish_index::snapshot::RefSource::Derived { .. }
        )),
        "no derived ref"
    );
    check_golden(snap.as_generation(), &fx.manifest);
    // The server opens it, and refuses a manifest it does not answer for.
    Server::open(&fx.manifest_path, &dir, None).unwrap();
    let m2_path = dir.with_file_name("changed.manifest.json");
    std::fs::write(&m2_path, serde_json::to_vec(&m2).unwrap()).unwrap();
    assert!(Server::open(&m2_path, &dir, None).is_err());
    // The same through the protocol: an overlay-only file is found.
    let s = Server::open(&fx.manifest_path, &dir, None).unwrap();
    // The server pins its generation: a compaction's GC leaves it alone.
    let st = lanternfish_index::update::compact(
        &dir,
        &fx.manifest,
        &lanternfish_core::SkipRules::LEGACY_D2,
        None,
    )
    .unwrap();
    assert!(st.extra["segments_pinned"].as_u64().unwrap() >= 1, "{st:?}");
    let r = call(
        &s,
        1,
        "tools/call",
        json!({"name": "search_code", "arguments": {"pattern": "healthHandler", "scope": "branch:*"}}),
    );
    let text = r["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("complete=true"), "{text}");
    assert!(text.contains("src/main.go"), "{text}");
}

fn call(s: &Server, id: u64, method: &str, params: Value) -> Value {
    let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string();
    s.handle_line(&line).unwrap()
}

/// A dependency graph that was built with other rules, or that names none, is
/// refused when the server is opened.
#[test]
fn a_graph_of_other_rules_is_refused() {
    let fx = setup();
    let dir = tempfile::tempdir().unwrap();
    let own = lanternfish_deps::facts::RESOLVER_VERSION;
    let open = |version: Option<&str>| {
        let graph = dir.path().join("graph.db");
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        let mut corpus = lanternfish_deps::Corpus::default();
        let resolved = lanternfish_deps::resolve::resolve(&mut corpus);
        lanternfish_deps::store::write_conn(&mut conn, &corpus, &resolved, &[]).unwrap();
        conn.execute_batch("DELETE FROM meta WHERE key = 'bf_resolver_version'")
            .unwrap();
        if let Some(v) = version {
            conn.execute("INSERT INTO meta VALUES ('bf_resolver_version', ?1)", [v])
                .unwrap();
        }
        let _ = std::fs::remove_file(&graph);
        conn.execute("VACUUM INTO ?1", [graph.to_str().unwrap()])
            .unwrap();
        Server::open(&fx.manifest_path, &fx.index_dir, Some(&graph)).map(|s| s.has_deps())
    };
    assert!(open(Some(own)).unwrap());
    for version in [Some("5"), Some("900"), None] {
        let e = format!("{:#}", open(version).unwrap_err());
        assert!(e.contains("run `lanternfish-deps build` again"), "{e}");
    }
}

#[test]
fn protocol_surface_without_deps() {
    let fx = setup();
    let s = Server::open(&fx.manifest_path, &fx.index_dir, None).unwrap();
    let init = call(
        &s,
        1,
        "initialize",
        json!({"protocolVersion": "2025-03-26"}),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    let instr = init["result"]["instructions"].as_str().unwrap();
    assert!(!instr.contains("deps"), "{instr}");
    assert!(
        s.handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .is_none()
    );
    let tools = call(&s, 2, "tools/list", json!({}));
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["search_code", "read_file", "list_refs"]);
    // A deps tool is unknown when deps are off.
    let r = call(
        &s,
        3,
        "tools/call",
        json!({"name": "deps_impact", "arguments": {"repo": "fixtures/alpha"}}),
    );
    assert_eq!(r["result"]["isError"], true);
    // Unknown method: JSON-RPC error. Bad JSON: parse error.
    assert_eq!(call(&s, 4, "nope", json!({}))["error"]["code"], -32601);
    assert_eq!(s.handle_line("{").unwrap()["error"]["code"], -32700);
    // Tool errors are results the model can read.
    let r = call(
        &s,
        5,
        "tools/call",
        json!({"name": "search_code", "arguments": {"pattern": "(?i)x"}}),
    );
    assert_eq!(r["result"]["isError"], true);
    let r = call(
        &s,
        6,
        "tools/call",
        json!({"name": "search_code", "arguments": {"pattern": "x", "scope": "repo:^nothing$"}}),
    );
    assert_eq!(r["result"]["isError"], true);
    // list_refs and read_file round-trip through git at the pinned commit.
    let r = call(
        &s,
        7,
        "tools/call",
        json!({"name": "list_refs", "arguments": {}}),
    );
    let text = r["result"]["content"][0]["text"].as_str().unwrap();
    let first = &fx.manifest.repos[0];
    assert!(text.contains(&first.repo_id), "{text}");
    let path = "long_line.txt";
    let r = call(
        &s,
        8,
        "tools/call",
        json!({"name": "read_file", "arguments": {"repo": "fixtures/edge", "path": path, "limit": 1}}),
    );
    assert_eq!(r["result"]["isError"], false, "{r}");
    let text = r["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("[line cut"), "{text}");
    let r = call(
        &s,
        9,
        "tools/call",
        json!({"name": "read_file", "arguments": {"repo": "fixtures/edge", "path": "../long_line.txt"}}),
    );
    assert_eq!(r["result"]["isError"], true);
    // Review LOW (content-rules): read_file serves no more than the index
    // indexes. The index is LEGACY_D2 (1 MiB): a file exactly at the cap
    // reads, one byte over is `file_too_large` (before: up to 16 MiB).
    let r = call(
        &s,
        10,
        "tools/call",
        json!({"name": "read_file", "arguments": {"repo": "fixtures/edge", "path": "exactly_1mib.txt", "limit": 1}}),
    );
    assert_eq!(r["result"]["isError"], false, "{r}");
    let r = call(
        &s,
        11,
        "tools/call",
        json!({"name": "read_file", "arguments": {"repo": "fixtures/edge", "path": "too_large.txt", "limit": 1}}),
    );
    assert_eq!(r["result"]["isError"], true, "{r}");
    let text = r["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("file_too_large"), "{text}");
    assert!(text.contains("limit 1048576"), "{text}");
}

/// Owner ruling (Stage 2): MCP `read_file` refuses a file a
/// `never_index_content` glob excludes exactly as it refuses one over the
/// cap: an error result `<reason>: "<path>" … path-only in the index`,
/// with the wire reason `excluded_by_config`, and none of its content.
#[test]
fn read_file_refuses_an_excluded_file_like_an_over_cap_one() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = fixtures::build(&dir.path().join("fx")).unwrap();
    let manifest_path = dir.path().join("fx/fixtures.manifest.json");
    let index_dir = dir.path().join("index");
    std::fs::create_dir_all(&index_dir).unwrap();
    let rules = lanternfish_core::SkipRules::LEGACY_D2
        .with_globs(
            vec![],
            vec![
                "long_line.txt".into(),
                "assets".into(),
                "assets/**".into(),
                "nope".into(),
                "nope/**".into(),
            ],
        )
        .unwrap();
    SpikeEngine::legacy_d2()
        .with_rules(rules)
        .index(&manifest, &index_dir)
        .unwrap();
    let s = Server::open(&manifest_path, &index_dir, None).unwrap();
    let read = |id: u64, path: &str| {
        let r = call(
            &s,
            id,
            "tools/call",
            json!({"name": "read_file", "arguments": {"repo": "fixtures/edge", "path": path, "limit": 1}}),
        );
        assert_eq!(r["result"]["isError"], true, "{r}");
        let t = r["result"]["content"][0]["text"].as_str().unwrap();
        t.strip_prefix("error: ").unwrap_or(t).to_string()
    };
    let over = read(1, "too_large.txt");
    let excl = read(2, "long_line.txt");
    for (text, reason, path) in [
        (&over, "file_too_large", "too_large.txt"),
        (&excl, "excluded_by_config", "long_line.txt"),
    ] {
        assert!(text.starts_with(&format!("{reason}: {path:?} ")), "{text}");
        assert!(text.ends_with("path-only in the index"), "{text}");
    }
    assert!(!excl.contains("[line cut"), "{excl}");

    // Review M2: existence and kind come first, as in the server's
    // `read_file`. A missing path and a directory under a never glob answer
    // exactly as they do with no glob, so the never list cannot be probed.
    let plain = setup();
    let p = Server::open(&plain.manifest_path, &plain.index_dir, None).unwrap();
    let answer = |s: &Server, path: &str| {
        call(
            s,
            3,
            "tools/call",
            json!({"name": "read_file", "arguments": {"repo": "fixtures/edge", "path": path}}),
        )["result"]
            .clone()
    };
    for path in ["nope/x.txt", "assets"] {
        let globbed = answer(&s, path);
        assert_eq!(globbed["isError"], true, "{path}: {globbed}");
        assert!(
            !globbed.to_string().contains("excluded_by_config"),
            "{path}: {globbed}"
        );
        assert_eq!(globbed, answer(&p, path), "{path}");
    }
}
