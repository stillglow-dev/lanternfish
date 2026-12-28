//! `read_file`, `list_tree`, `glob`, `list_refs`, `explain_query` and the
//! stubs, in process, on the synthetic fixtures (design §10):
//!
//! - **Truth**: `glob` over every ref equals the mirror's own `ls-tree`
//!   (zero false negatives, path-only entries included); `read_file`
//!   equals the blob bytes; `contains_commit` equals `git for-each-ref
//!   --contains`.
//! - **Path-only entries** are listed with their reason, never dropped;
//!   non-UTF-8 paths are counted in `skipped[]`.
//! - **Restricted-corpus oracle**: bob's and carol's whole responses
//!   (structured and text) on the full index equal the responses on an
//!   index of only their visible refs, across every tool, with tokens
//!   normalized to first-appearance order.

#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/fixture_dir.rs"]
mod dirs;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use lanternfish_core::fixtures;
use lanternfish_core::git::{GitRepo, git_cmd};
use lanternfish_core::{Engine, Manifest};
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::RepoInfo;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::trees::{MirrorTrees, NotListed, TreeItem, TreeListing, TreeSource};
use lanternfish_server::visibility::{AllVisible, RefSetVisibility, Visibility};
use serde_json::{Value, json};

struct Built {
    manifest: Manifest,
    snap: Arc<dyn IndexSnapshot>,
}

struct Fixture {
    root: PathBuf,
    full: Built,
    bob: OnceLock<Built>,
    carol: OnceLock<Built>,
}

impl Fixture {
    fn bob(&self) -> &Built {
        self.bob.get_or_init(|| {
            build(
                &restrict(&self.full.manifest, bob_sees),
                &self.root.join("bob"),
            )
        })
    }

    fn carol(&self) -> &Built {
        self.carol.get_or_init(|| {
            build(
                &restrict(&self.full.manifest, carol_sees),
                &self.root.join("carol"),
            )
        })
    }
}

const BOB: &[&str] = &[
    "fixtures/*",
    "!fixtures/alpha-fork",
    "!fixtures/alpha@refs/heads/feature-x",
];
const CAROL: &[&str] = &["fixtures/alpha@refs/heads/main"];
const DAVE: &[&str] = &["fixtures/alpha@refs/heads/release-1.0"];

fn bob_sees(repo: &str, rf: &str) -> bool {
    repo.starts_with("fixtures/")
        && repo != "fixtures/alpha-fork"
        && !(repo == "fixtures/alpha" && rf == "refs/heads/feature-x")
}

fn carol_sees(repo: &str, rf: &str) -> bool {
    repo == "fixtures/alpha" && rf == "refs/heads/main"
}

fn restrict(m: &Manifest, keep: fn(&str, &str) -> bool) -> Manifest {
    let mut r = m.clone();
    for repo in &mut r.repos {
        let id = repo.repo_id.clone();
        repo.refs.retain(|rf| keep(&id, &rf.name));
    }
    r.repos.retain(|repo| !repo.refs.is_empty());
    r.validate().unwrap();
    r
}

fn build(m: &Manifest, dir: &Path) -> Built {
    let idx = dir.join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2().index(m, &idx).unwrap();
    Built {
        manifest: m.clone(),
        snap: Arc::new(SpikeSnapshot::open(m, &idx, 1).unwrap()),
    }
}

fn fixture() -> &'static Fixture {
    static F: OnceLock<Fixture> = OnceLock::new();
    F.get_or_init(|| {
        let root = dirs::fixture_dir();
        let m = fixtures::build(&root.join("fixtures")).unwrap();
        Fixture {
            full: build(&m, &root.join("full")),
            bob: OnceLock::new(),
            carol: OnceLock::new(),
            root,
        }
    })
}

fn clock() -> Arc<ManualClock> {
    Arc::new(ManualClock::fixed())
}

fn core(snap: &Arc<dyn IndexSnapshot>, vis: Arc<dyn Visibility>, budgets: Budgets) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(snap.clone())),
        vis,
        clock(),
        CoreConfig {
            budgets,
            ..Default::default()
        },
    )
}

fn all_visible(snap: &Arc<dyn IndexSnapshot>) -> Core {
    core(
        snap,
        Arc::new(AllVisible::new(clock().now())),
        Budgets::default(),
    )
}

fn ref_sets(snap: &Arc<dyn IndexSnapshot>, budgets: Budgets) -> Core {
    let v = RefSetVisibility::from_rules(
        [("bob", BOB), ("carol", CAROL), ("dave", DAVE)],
        clock().now(),
    )
    .unwrap();
    core(snap, Arc::new(v), budgets)
}

/// `{structured, text}` or `{"error": …, text}`.
fn call(core: &Core, who: &str, tool: &str, args: &Value) -> Value {
    match tools::call(core, &Principal::user(who), tool, args, CancelToken::new()) {
        Ok(o) => json!({"ok": o.structured, "text": o.text}),
        Err(e) => json!({"err": e.to_json(), "text": tools::error_text(&e)}),
    }
}

fn ok(v: &Value) -> &Value {
    assert!(v.get("ok").is_some(), "expected success, got {v}");
    &v["ok"]
}

fn err_code(v: &Value) -> &str {
    v["err"]["error"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("expected an error, got {v}"))
}

fn repo_entry<'a>(m: &'a Manifest, id: &str) -> &'a lanternfish_core::RepoEntry {
    m.repo(id).unwrap()
}

fn tip(m: &Manifest, repo: &str, rf: &str) -> String {
    repo_entry(m, repo)
        .refs
        .iter()
        .find(|r| r.name == rf)
        .unwrap()
        .commit
        .clone()
}

// ------------------------------------------------------------------ truth

#[test]
fn glob_everything_equals_ls_tree_on_every_ref() {
    let f = fixture();
    let c = all_visible(&f.full.snap);
    let v = call(
        &c,
        "alice",
        "glob",
        &json!({"pattern": "**", "refs": ["refs/**"], "k": 10000}),
    );
    let env = ok(&v);
    let got: BTreeSet<(String, String, String)> = env["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["repo"].as_str().unwrap().to_string(),
                r["ref"].as_str().unwrap().to_string(),
                r["path"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    let mut want = BTreeSet::new();
    let mut non_utf8 = 0;
    for repo in &f.full.manifest.repos {
        let g = GitRepo::open(&repo.mirror_path).unwrap();
        for rf in &repo.refs {
            for e in g.ls_tree(&rf.root_tree).unwrap() {
                match e.path_str() {
                    Some(p) => {
                        want.insert((repo.repo_id.clone(), rf.name.clone(), p.to_string()));
                    }
                    None => non_utf8 += 1,
                }
            }
        }
    }
    assert_eq!(got, want);
    assert!(non_utf8 > 0, "the fixtures have a non-UTF-8 path");
    // Not complete: the non-UTF-8 paths are counted, never dropped silently.
    assert_eq!(env["complete"], json!(false));
    let skipped: u64 = env["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["reason"] == "non_utf8_path")
        .map(|s| s["count"].as_u64().unwrap())
        .sum();
    assert_eq!(skipped, non_utf8);
    // Canonical order.
    let order: Vec<(String, String, String)> = env["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["repo"].as_str().unwrap().into(),
                r["ref"].as_str().unwrap().into(),
                r["path"].as_str().unwrap().into(),
            )
        })
        .collect();
    let mut sorted = order.clone();
    sorted.sort();
    assert_eq!(order, sorted);
}

#[test]
fn glob_k_is_an_exact_canonical_prefix() {
    let f = fixture();
    let c = all_visible(&f.full.snap);
    let all = call(
        &c,
        "alice",
        "glob",
        &json!({"pattern": "**/*.go", "refs": ["refs/**"]}),
    );
    let all = ok(&all)["results"].as_array().unwrap().clone();
    assert!(all.len() > 3);
    let cut = call(
        &c,
        "alice",
        "glob",
        &json!({"pattern": "**/*.go", "refs": ["refs/**"], "k": 3}),
    );
    let cut = ok(&cut);
    assert_eq!(cut["complete"], json!(false));
    assert_eq!(cut["truncation_reason"]["kind"], "k_limit");
    assert_eq!(cut["exact_topk"], json!(true));
    assert_eq!(cut["results"].as_array().unwrap()[..], all[..3]);
    let exact = call(
        &c,
        "alice",
        "glob",
        &json!({"pattern": "**/*.go", "refs": ["refs/**"], "k": all.len()}),
    );
    assert_eq!(ok(&exact)["complete"], json!(true));
}

#[test]
fn path_only_entries_are_listed_with_reasons() {
    let f = fixture();
    let c = all_visible(&f.full.snap);
    let v = call(&c, "alice", "list_tree", &json!({"repo": "fixtures/edge"}));
    let env = ok(&v);
    let e = |p: &str| {
        env["results"]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["path"] == p)
            .unwrap_or_else(|| panic!("{p} missing from {env}"))
            .clone()
    };
    assert_eq!(e("binary.bin")["reason"], "binary");
    assert_eq!(e("too_large.txt")["reason"], "file_too_large");
    assert_eq!(e("exactly_1mib.txt")["searchable"], json!(true));
    assert_eq!(e("late_nul.txt")["searchable"], json!(true));
    assert_eq!(e("link_to_crlf")["kind"], "symlink");
    assert_eq!(e("link_to_crlf")["reason"], "symlink");
    assert_eq!(e("dir with space")["kind"], "dir");
    assert!(e("dir with space").get("searchable").is_none());
    assert_eq!(e("vendor")["kind"], "dir");
    assert_eq!(
        env["results"]["indexed_commit"],
        tip(&f.full.manifest, "fixtures/edge", "refs/heads/main")
    );
    // depth 1: nothing below the first level.
    assert!(
        env["results"]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| !e["path"].as_str().unwrap().contains('/'))
    );
    // The non-UTF-8 path is at the root: counted, not silent.
    assert_eq!(env["complete"], json!(false));
    assert_eq!(env["skipped"][0]["reason"], "non_utf8_path");
    assert_eq!(env["skipped"][0]["count"], json!(1));

    let deep = call(
        &c,
        "alice",
        "list_tree",
        &json!({"repo": "fixtures/edge", "path": "vendor", "depth": 3}),
    );
    let deep = ok(&deep);
    assert_eq!(deep["complete"], json!(true));
    assert_eq!(deep["results"]["entries"][0]["path"], "vendor/submodule");
    assert_eq!(deep["results"]["entries"][0]["kind"], "submodule");
    assert_eq!(deep["results"]["entries"][0]["reason"], "submodule");
    let lfs = call(
        &c,
        "alice",
        "glob",
        &json!({"pattern": "assets/**", "scope": {"repos": ["fixtures/edge"]}}),
    );
    assert_eq!(ok(&lfs)["results"][0]["reason"], "lfs_pointer");

    for (args, code) in [
        (
            json!({"repo": "fixtures/edge", "path": "crlf.txt"}),
            "not_a_directory",
        ),
        (
            json!({"repo": "fixtures/edge", "path": "nope"}),
            "unknown_path",
        ),
        (
            json!({"repo": "fixtures/edge", "depth": 4}),
            "invalid_argument",
        ),
        (
            json!({"repo": "fixtures/edge", "path": "./src"}),
            "invalid_path",
        ),
        (
            json!({"repo": "fixtures/edge", "ref": "nope"}),
            "unknown_ref",
        ),
        (json!({"repo": "fixtures/nope"}), "unknown_repo"),
    ] {
        assert_eq!(
            err_code(&call(&c, "alice", "list_tree", &args)),
            code,
            "{args}"
        );
    }
}

/// `list_tree`'s cursor (lane `list-tree-cursor`) on the edge fixture: a
/// listing paged one entry at a time names its non-UTF-8 path on every
/// page, and every page, the last included, is `complete: false`, so no
/// page reads as the whole listing; the entries are the one-page answer's.
#[test]
fn every_list_tree_page_names_the_non_utf8_path() {
    let f = fixture();
    let whole = call(
        &all_visible(&f.full.snap),
        "alice",
        "list_tree",
        &json!({"repo": "fixtures/edge", "depth": 2}),
    );
    let whole = ok(&whole).clone();
    let skip = whole["skipped"].clone();
    assert_eq!(skip[0]["reason"], "non_utf8_path");
    let c = core(
        &f.full.snap,
        Arc::new(AllVisible::new(clock().now())),
        Budgets {
            response_bytes: 1,
            ..Budgets::default()
        },
    );
    let mut args = json!({"repo": "fixtures/edge", "depth": 2});
    let mut got = Vec::new();
    let mut pages = 0;
    loop {
        let v = call(&c, "alice", "list_tree", &args);
        let e = ok(&v);
        pages += 1;
        assert_eq!(e["skipped"], skip, "{v}");
        assert_eq!(e["complete"], json!(false), "{v}");
        let rows = e["results"]["entries"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{v}");
        got.extend(rows.iter().cloned());
        match e["results"].get("cursor") {
            Some(cur) => args["cursor"] = cur.clone(),
            None => {
                // The last page: cut by nothing but the unnamed path.
                assert!(e["truncation_reason"].is_null(), "{v}");
                break;
            }
        }
    }
    assert_eq!(&Value::Array(got), &whole["results"]["entries"]);
    assert!(pages > 3, "{pages}");
}

#[test]
fn read_file_windows_and_errors() {
    let f = fixture();
    let c = all_visible(&f.full.snap);
    let m = &f.full.manifest;
    // Bytes equal the blob at the pinned commit.
    let alpha = repo_entry(m, "fixtures/alpha");
    let g = GitRepo::open(&alpha.mirror_path).unwrap();
    let main = alpha
        .refs
        .iter()
        .find(|r| r.name == "refs/heads/main")
        .unwrap();
    let entry = g
        .ls_tree(&main.root_tree)
        .unwrap()
        .into_iter()
        .find(|e| e.path == b"src/main.go")
        .unwrap();
    let blob = g.blob_reader().unwrap().read(&entry.oid).unwrap().unwrap();
    let want: Vec<String> = lanternfish_core::split_lines(&blob)
        .map(|(_, l)| String::from_utf8_lossy(l).into_owned())
        .collect();
    let v = call(
        &c,
        "alice",
        "read_file",
        &json!({"repo": "fixtures/alpha", "path": "src/main.go"}),
    );
    let w = &ok(&v)["results"];
    assert_eq!(w["total_lines"], json!(want.len()));
    assert_eq!(w["next_offset"], Value::Null);
    assert_eq!(w["indexed_commit"], json!(main.commit));
    let got: Vec<String> = w["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l[1].as_str().unwrap().to_string())
        .collect();
    assert_eq!(got, want);
    assert!(
        v["text"]
            .as_str()
            .unwrap()
            .starts_with("fixtures/alpha@refs/heads/main:src/main.go lines 1-")
    );

    // A window and its continuation.
    let w2 = call(
        &c,
        "alice",
        "read_file",
        &json!({"repo": "fixtures/alpha", "path": "src/main.go", "offset": 2, "limit": 3}),
    );
    let w2 = &ok(&w2)["results"];
    assert_eq!(w2["lines"][0][0], json!(2));
    assert_eq!(w2["lines"].as_array().unwrap().len(), 3);
    assert_eq!(w2["next_offset"], json!(5));

    // Long lines are cut and counted; the 1 MiB file is text.
    let long = call(
        &c,
        "alice",
        "read_file",
        &json!({"repo": "fixtures/edge", "path": "long_line.txt"}),
    );
    assert_eq!(ok(&long)["results"]["cut_lines"], json!(1));
    let mib = call(
        &c,
        "alice",
        "read_file",
        &json!({"repo": "fixtures/edge", "path": "exactly_1mib.txt"}),
    );
    assert_eq!(ok(&mib)["results"]["size"], json!(1 << 20));
    // Path-only entries say why.
    for (path, reason) in [
        ("binary.bin", "binary"),
        ("too_large.txt", "file_too_large"),
        ("assets/model.bin", "lfs_pointer"),
        ("link_to_crlf", "symlink"),
        ("vendor/submodule", "submodule"),
    ] {
        let v = call(
            &c,
            "alice",
            "read_file",
            &json!({"repo": "fixtures/edge", "path": path}),
        );
        if path == "assets/model.bin" && err_code(&v) == "unknown_path" {
            // The LFS fixture's name is checked by the glob test above.
            continue;
        }
        assert_eq!(err_code(&v), "not_text", "{path}");
        assert_eq!(v["err"]["error"]["reason"], reason, "{path}");
    }
    for (args, code) in [
        (
            json!({"repo": "fixtures/edge", "path": "dir with space"}),
            "not_a_file",
        ),
        (
            json!({"repo": "fixtures/edge", "path": "nope.txt"}),
            "unknown_path",
        ),
        (
            json!({"repo": "fixtures/edge", "path": "crlf.txt", "offset": 0}),
            "invalid_argument",
        ),
        (
            json!({"repo": "fixtures/edge", "path": "crlf.txt", "offset": 99}),
            "invalid_argument",
        ),
        (
            json!({"repo": "fixtures/edge", "path": "crlf.txt", "limit": 501}),
            "invalid_argument",
        ),
        (
            json!({"repo": "fixtures/edge", "path": "/crlf.txt"}),
            "invalid_path",
        ),
        (
            json!({"repo": "fixtures/edge", "path": "crlf.txt", "principal": "alice"}),
            "invalid_argument",
        ),
    ] {
        assert_eq!(
            err_code(&call(&c, "alice", "read_file", &args)),
            code,
            "{args}"
        );
    }
    let empty = call(
        &c,
        "alice",
        "read_file",
        &json!({"repo": "fixtures/edge", "path": "empty.txt"}),
    );
    assert_eq!(ok(&empty)["results"]["total_lines"], json!(0));
}

#[test]
fn lfs_pointer_name_is_what_read_file_checks() {
    // Keeps `read_file_windows_and_errors` honest: the LFS pointer's path.
    let f = fixture();
    let c = all_visible(&f.full.snap);
    let v = call(
        &c,
        "alice",
        "glob",
        &json!({"pattern": "assets/**", "scope": {"repos": ["fixtures/edge"]}}),
    );
    let p = ok(&v)["results"][0]["path"].as_str().unwrap().to_string();
    let r = call(
        &c,
        "alice",
        "read_file",
        &json!({"repo": "fixtures/edge", "path": p}),
    );
    assert_eq!(err_code(&r), "not_text");
    assert_eq!(r["err"]["error"]["reason"], "lfs_pointer");
}

#[test]
fn list_refs_and_contains_commit_equal_git() {
    let f = fixture();
    let c = all_visible(&f.full.snap);
    let m = &f.full.manifest;
    for repo in &m.repos {
        let v = call(&c, "alice", "list_refs", &json!({"repo": repo.repo_id}));
        let refs = ok(&v)["results"]["refs"].as_array().unwrap().clone();
        let names: Vec<&str> = refs.iter().map(|r| r["name"].as_str().unwrap()).collect();
        let mut want: Vec<&str> = repo.refs.iter().map(|r| r.name.as_str()).collect();
        want.sort();
        assert_eq!(names, want);
        for r in &refs {
            assert_eq!(
                r["is_default"],
                json!(r["name"] == json!(repo.default_branch)),
                "{r}"
            );
            assert_eq!(
                r["commit"],
                json!(tip(m, &repo.repo_id, r["name"].as_str().unwrap()))
            );
        }
        // contains_commit for every tip of every repo (forks share history).
        for other in &m.repos {
            for t in &other.refs {
                let v = call(
                    &c,
                    "alice",
                    "list_refs",
                    &json!({"repo": repo.repo_id, "contains_commit": t.commit.to_uppercase()}),
                );
                let got: Vec<String> = ok(&v)["results"]["refs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|r| r["name"].as_str().unwrap().to_string())
                    .collect();
                let mut cmd = git_cmd(&repo.mirror_path);
                cmd.args([
                    "for-each-ref",
                    "--format=%(refname)",
                    "--contains",
                    &t.commit,
                ]);
                let out = cmd.output().unwrap();
                let mut want: Vec<String> = if out.status.success() {
                    String::from_utf8(out.stdout)
                        .unwrap()
                        .lines()
                        .map(String::from)
                        .collect()
                } else {
                    Vec::new()
                };
                want.sort();
                assert_eq!(got, want, "{} contains {}", repo.repo_id, t.commit);
                assert_eq!(ok(&v)["results"]["contains_commit"], json!(t.commit));
            }
        }
    }
    let alpha = "fixtures/alpha";
    let tags = call(
        &c,
        "alice",
        "list_refs",
        &json!({"repo": alpha, "kind": "tag"}),
    );
    assert!(
        ok(&tags)["results"]["refs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["kind"] == "tag")
    );
    let g = call(
        &c,
        "alice",
        "list_refs",
        &json!({"repo": alpha, "glob": "!refs/tags/*"}),
    );
    assert!(
        ok(&g)["results"]["refs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["kind"] == "branch")
    );
    let random = "0123456789abcdef0123456789abcdef01234567";
    let none = call(
        &c,
        "alice",
        "list_refs",
        &json!({"repo": alpha, "contains_commit": random}),
    );
    assert_eq!(ok(&none)["results"]["refs"], json!([]));
    for (cc, code) in [
        ("0123456", "invalid_commit"),
        (&"a".repeat(64)[..], "invalid_commit"),
        ("zz23456789abcdef0123456789abcdef01234567", "invalid_commit"),
    ] {
        let v = call(
            &c,
            "alice",
            "list_refs",
            &json!({"repo": alpha, "contains_commit": cc}),
        );
        assert_eq!(err_code(&v), code, "{cc}");
    }
}

#[test]
fn explain_query_reports_plans_and_post_acl_candidates() {
    let f = fixture();
    let c = all_visible(&f.full.snap);
    let v = call(
        &c,
        "alice",
        "explain_query",
        &json!({"query": "healthHandler", "refs": ["refs/**"]}),
    );
    let r = &ok(&v)["results"];
    assert_eq!(r["class"], "interactive");
    assert_eq!(r["atoms"][0]["full_scan"], json!(false));
    assert!(r["atoms"][0]["grams"].as_u64().unwrap() > 0);
    assert_eq!(r["atoms"][0]["effective_regex"], "(?-u)healthHandler");
    assert!(r["candidates"]["docs"].as_u64().unwrap() >= 1);
    let scan = call(
        &c,
        "alice",
        "explain_query",
        &json!({"query": ".", "regex": true, "k": null}),
    );
    let s = &ok(&scan)["results"];
    assert_eq!(s["atoms"][0]["full_scan"], json!(true));
    assert_eq!(s["class"], "batch");
    assert!(!s["warnings"].as_array().unwrap().is_empty());
    assert_eq!(
        err_code(&call(&c, "alice", "explain_query", &json!({"query": ""}))),
        "invalid_query"
    );
}

/// No tool is a stub any more (S14 made `compare_revisions` real); an
/// argument naming a principal is refused, and an unknown tool is
/// `unknown_tool`.
#[test]
fn no_tool_is_a_stub() {
    let f = fixture();
    let c = all_visible(&f.full.snap);
    let args = json!({"repo": "fixtures/alpha", "base": "v0.9", "head": "main"});
    let v = call(&c, "alice", "compare_revisions", &args);
    assert!(v.get("ok").is_some(), "{v}");
    assert!(!tools::definitions().iter().any(|d| {
        d["description"]
            .as_str()
            .unwrap()
            .contains("not_implemented")
    }));
    let mut bad = args.clone();
    bad["principal"] = json!("alice");
    assert_eq!(
        err_code(&call(&c, "alice", "compare_revisions", &bad)),
        "invalid_argument"
    );
    assert_eq!(
        err_code(&call(&c, "alice", "rm_rf", &json!({}))),
        "unknown_tool"
    );
}

#[test]
fn tool_definitions_are_frozen() {
    let defs = tools::definitions();
    let names: Vec<&str> = defs.iter().map(|d| d["name"].as_str().unwrap()).collect();
    assert_eq!(names, tools::TOOL_NAMES);
    for d in &defs {
        assert_eq!(
            d["annotations"]["readOnlyHint"],
            json!(true),
            "{}",
            d["name"]
        );
        assert_eq!(d["inputSchema"]["type"], "object");
        assert_eq!(d["inputSchema"]["additionalProperties"], json!(false));
        assert!(d["description"].as_str().unwrap().len() > 40);
    }
    // The schema keys equal what the tools accept: every listed property
    // deserializes (no unknown-field error) for the real tools.
    let f = fixture();
    let c = all_visible(&f.full.snap);
    for d in &defs {
        let name = d["name"].as_str().unwrap();
        let props = d["inputSchema"]["properties"].as_object().unwrap();
        for key in props.keys() {
            let v = call(&c, "alice", name, &json!({key: Value::Null}));
            if let Some(e) = v["err"]["error"]["detail"].as_str() {
                assert!(!e.contains("unknown field"), "{name}.{key}: {e}");
            }
        }
    }
}

// ------------------------------------------------ dave: invisible default

#[test]
fn invisible_default_answers_like_head_and_is_never_revealed() {
    let f = fixture();
    let c = ref_sets(&f.full.snap, Budgets::default());
    let none = call(
        &c,
        "dave",
        "read_file",
        &json!({"repo": "fixtures/alpha", "path": "README.md"}),
    );
    let head = call(
        &c,
        "dave",
        "read_file",
        &json!({"repo": "fixtures/alpha", "ref": "HEAD", "path": "README.md"}),
    );
    assert_eq!(err_code(&none), "unknown_ref");
    assert_eq!(none, head);
    let lt = call(&c, "dave", "list_tree", &json!({"repo": "fixtures/alpha"}));
    assert_eq!(lt["err"], none["err"]);
    let refs = call(&c, "dave", "list_refs", &json!({"repo": "fixtures/alpha"}));
    let rows = ok(&refs)["results"]["refs"].as_array().unwrap().clone();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["name"], "refs/heads/release-1.0");
    assert_eq!(rows[0]["is_default"], json!(false));
    let ok_read = call(
        &c,
        "dave",
        "read_file",
        &json!({"repo": "fixtures/alpha", "ref": "release-1.0", "path": "README.md"}),
    );
    ok(&ok_read);
    // glob with no refs: a no_visible_default skip, not a silent drop.
    let g = call(&c, "dave", "glob", &json!({"pattern": "**"}));
    let g = ok(&g);
    assert_eq!(g["results"], json!([]));
    assert_eq!(g["skipped"][0]["reason"], "no_visible_default");
}

// ------------------------------------------- restricted-corpus oracle

/// Replace each distinct snapshot token (in the envelope and the text) by
/// its first-appearance index.
fn normalize(seq: &mut [Value]) {
    let mut seen: Vec<String> = Vec::new();
    for v in seq {
        let tok = v["ok"]
            .get("snapshot")
            .and_then(Value::as_str)
            .map(String::from);
        if let Some(t) = tok {
            let i = seen.iter().position(|x| *x == t).unwrap_or_else(|| {
                seen.push(t.clone());
                seen.len() - 1
            });
            let name = format!("T{i}");
            v["ok"]["snapshot"] = json!(name);
            let text = v["text"].as_str().unwrap().replace(&t, &name);
            v["text"] = json!(text);
        }
    }
}

/// `(tool, args)` across every tool, mixing visible, invisible and
/// nonexistent targets.
fn battery(full: &Manifest) -> Vec<(&'static str, Value)> {
    let repos = [
        "fixtures/alpha",
        "fixtures/alpha-fork",
        "fixtures/vendorer",
        "fixtures/edge",
        "fixtures/nope",
        "alpha-fork",
        "alpha",
    ];
    let refs = [
        None,
        Some("main"),
        Some("HEAD"),
        Some("feature-x"),
        Some("refs/heads/feature-x"),
        Some("release-1.0"),
        Some("v1.0"),
        Some("refs/tags/v0.9"),
        Some("trunk"),
        Some("nope"),
    ];
    let paths = [
        "src/main.go",
        "src/feature_x.go",
        "src/http_client.go",
        "README.md",
        "config/app.yaml",
        "go.mod",
        "binary.bin",
        "nope.txt",
        "src",
    ];
    let dirs = ["", "src", "vendor", "nope", "src/main.go"];
    let mut out = Vec::new();
    for repo in repos {
        for rf in refs {
            for path in paths {
                let mut a = json!({"repo": repo, "path": path, "limit": 7});
                if let Some(r) = rf {
                    a["ref"] = json!(r);
                }
                out.push(("read_file", a));
            }
            for dir in dirs {
                let mut a = json!({"repo": repo, "path": dir, "depth": 2});
                if let Some(r) = rf {
                    a["ref"] = json!(r);
                }
                out.push(("list_tree", a));
            }
        }
        out.push(("list_refs", json!({"repo": repo})));
        out.push(("list_refs", json!({"repo": repo, "kind": "branch"})));
        out.push((
            "list_refs",
            json!({"repo": repo, "glob": "refs/heads/feature-*"}),
        ));
        // Every tip of every repo, visible or not, and a random id.
        for other in &full.repos {
            for t in &other.refs {
                out.push((
                    "list_refs",
                    json!({"repo": repo, "contains_commit": t.commit}),
                ));
            }
        }
        out.push((
            "list_refs",
            json!({"repo": repo, "contains_commit": "0123456789abcdef0123456789abcdef01234567"}),
        ));
    }
    let scopes = [
        Value::Null,
        json!({"repos": ["fixtures/alpha"]}),
        json!({"repos": ["fixtures/alpha-fork"]}),
        json!({"repos": ["alpha-fork", "fixtures/vendorer"]}),
        // Refused (LOW 4), identically on A and R.
        json!({"repos": []}),
    ];
    let ref_lists = [
        Value::Null,
        json!([]),
        json!(["refs/**"]),
        json!(["feature-x"]),
        json!(["refs/heads/feature-*"]),
        json!(["!refs/tags/*"]),
        json!(["main", "nope"]),
    ];
    for pattern in [
        "**",
        "**/*.go",
        "src/*",
        "src/feature_x.go",
        "{README.md,go.mod}",
    ] {
        for scope in &scopes {
            for refs in &ref_lists {
                for k in [Value::Null, json!(2)] {
                    let mut a = json!({"pattern": pattern});
                    if !scope.is_null() {
                        a["scope"] = scope.clone();
                    }
                    if !refs.is_null() {
                        a["refs"] = refs.clone();
                    }
                    if !k.is_null() {
                        a["k"] = k;
                    }
                    out.push(("glob", a));
                }
            }
        }
    }
    for q in [
        "healthHandler",
        "retries",
        "FEATURE_X",
        "func",
        "HttpClient",
        "zzz_not_anywhere",
    ] {
        for refs in &ref_lists {
            let mut a = json!({"query": q});
            if !refs.is_null() {
                a["refs"] = refs.clone();
            }
            out.push(("explain_query", a.clone()));
            a["case_sensitive"] = json!(false);
            a["mode"] = json!("repo_counts");
            out.push(("explain_query", a));
        }
    }
    out.push((
        "explain_query",
        json!({"query": "case:yes retries or feature -repo:alpha$", "syntax": "zoekt", "refs": ["refs/**"]}),
    ));
    out.push((
        "compare_revisions",
        json!({"repo": "fixtures/alpha-fork", "base": "main", "head": "v1.0"}),
    ));
    for mode in ["exact", "near"] {
        out.push((
            "where_else",
            json!({"target": {"file": {"repo": "fixtures/alpha-fork", "ref": "main",
                "path": "src/http_client.go"}}, "mode": mode}),
        ));
        out.push((
            "where_else",
            json!({"target": {"file": {"repo": "fixtures/alpha", "path": "src/http_client.go"}},
                "mode": mode, "refs": ["refs/heads/*"]}),
        ));
    }
    out.push((
        "where_else",
        json!({"target": {"snippet": "package main\n"}, "k": 3}),
    ));
    // Detailed rendering of a few.
    for (tool, a) in out.clone().into_iter().step_by(37) {
        let mut a = a;
        a["response_format"] = json!("detailed");
        out.push((tool, a));
    }
    // R107: a match among files at non-UTF-8 paths is disclosed only on
    // refs the caller can see (hidden equals absent).
    for args in [
        json!({"query": "NON_UTF8_PATH_MARKER", "refs": ["refs/**"], "k": null}),
        json!({"query": "NON_UTF8_PATH_MARKER"}),
        json!({"query": "NON_UTF8_PATH_MARKER", "scope": {"path": "**"}}),
        json!({"query": "MARKER", "refs": ["refs/**"], "k": null}),
    ] {
        out.push(("search_code", args.clone()));
        out.push(("explain_query", args));
    }
    out
}

fn restricted_oracle(who: &str, restricted: &Built) {
    let f = fixture();
    let a = ref_sets(&f.full.snap, Budgets::default());
    let r = all_visible(&restricted.snap);
    let battery = battery(&f.full.manifest);
    let mut sa = Vec::new();
    let mut sr = Vec::new();
    for (tool, args) in &battery {
        sa.push(call(&a, who, tool, args));
        sr.push(call(&r, "anyone", tool, args));
        // Resume the lease just issued: the token pattern must match too.
        if let Some(tok) = sa.last().unwrap()["ok"]["snapshot"].as_str() {
            let mut args2 = args.clone();
            args2["snapshot"] = json!(tok);
            sa.push(call(&a, who, tool, &args2));
            let tok_r = sr.last().unwrap()["ok"]["snapshot"].as_str().unwrap_or("x");
            let mut args3 = args.clone();
            args3["snapshot"] = json!(tok_r);
            sr.push(call(&r, "anyone", tool, &args3));
        }
    }
    normalize(&mut sa);
    normalize(&mut sr);
    assert_eq!(sa.len(), sr.len(), "{who}: the call sequences diverged");
    let mut oks = 0;
    for (i, (va, vr)) in sa.iter().zip(&sr).enumerate() {
        assert_eq!(va, vr, "{who} call #{i}");
        oks += usize::from(va.get("ok").is_some());
    }
    assert!(oks > 100, "{who}: the battery must succeed often ({oks})");
}

#[test]
fn restricted_oracle_bob() {
    restricted_oracle("bob", fixture().bob());
}

#[test]
fn restricted_oracle_carol() {
    restricted_oracle("carol", fixture().carol());
}

/// Foreign and garbage snapshot tokens give the identical error.
#[test]
fn foreign_snapshot_tokens_are_garbage() {
    let f = fixture();
    let c = ref_sets(&f.full.snap, Budgets::default());
    let args = json!({"repo": "fixtures/alpha", "path": "README.md"});
    let alice_core = all_visible(&f.full.snap);
    let _ = alice_core;
    let carol = call(&c, "carol", "read_file", &args);
    let tok = ok(&carol)["snapshot"].as_str().unwrap().to_string();
    let mut stolen = args.clone();
    stolen["snapshot"] = json!(tok);
    let mut garbage = args.clone();
    garbage["snapshot"] = json!("lfs1.AAAAAAAAAAAAAAAAAAAAAA");
    let a = call(&c, "bob", "read_file", &stolen);
    let b = call(&c, "bob", "read_file", &garbage);
    assert_eq!(err_code(&a), "snapshot_expired");
    assert_eq!(a, b);
}

/// `git for-each-ref --contains` of `commit` in `repo`, as ref names.
fn git_contains(mirror: &Path, commit: &str) -> Vec<String> {
    let mut cmd = git_cmd(mirror);
    cmd.args(["for-each-ref", "--format=%(refname)", "--contains", commit]);
    let out = cmd.output().unwrap();
    assert!(out.status.success());
    let mut v: Vec<String> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(String::from)
        .collect();
    v.sort();
    v
}

fn contains_names(c: &Core, who: &str, repo: &str, commit: &str) -> Vec<String> {
    let v = call(
        c,
        who,
        "list_refs",
        &json!({"repo": repo, "contains_commit": commit}),
    );
    ok(&v)["results"]["refs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap().to_string())
        .collect()
}

/// A tag object is never peeled: an annotated tag's id (here one no ref
/// names, as for a hidden or deleted tag) answers like an absent id, not
/// like the commit it points at (design §4.3). A commit only a hidden ref
/// holds answers with the visible refs that contain it, without an error.
#[test]
fn contains_commit_never_peels_and_ignores_hidden_existence() {
    let f = fixture();
    let m = &f.full.manifest;
    let alpha = repo_entry(m, "fixtures/alpha");
    let main = tip(m, "fixtures/alpha", "refs/heads/main");
    // A dangling annotated tag object on main's tip: written as a loose
    // object only, so no ref ever names it.
    let body = format!(
        "object {main}\ntype commit\ntag secret-1\ntagger T <t@example.test> 0 +0000\n\nsecret\n"
    );
    let mut cmd = git_cmd(&alpha.mirror_path);
    cmd.args(["hash-object", "-t", "tag", "-w", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    {
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(body.as_bytes())
            .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let tag = String::from_utf8(out.stdout).unwrap().trim().to_string();
    assert_ne!(tag, main);
    // git itself would peel it.
    assert!(!git_contains(&alpha.mirror_path, &tag).is_empty());
    let all = all_visible(&f.full.snap);
    let bob = ref_sets(&f.full.snap, Budgets::default());
    let random = "0123456789abcdef0123456789abcdef01234567";
    for (c, who) in [(&all, "alice"), (&bob, "bob")] {
        assert_eq!(
            contains_names(c, who, "fixtures/alpha", &tag),
            Vec::<String>::new(),
            "{who}: a tag object must answer like an absent id"
        );
        assert_eq!(
            contains_names(c, who, "fixtures/alpha", random),
            Vec::<String>::new()
        );
        // A tree id is not a commit either.
        let tree = &alpha
            .refs
            .iter()
            .find(|r| r.name == "refs/heads/main")
            .unwrap()
            .root_tree;
        assert_eq!(
            contains_names(c, who, "fixtures/alpha", tree),
            Vec::<String>::new()
        );
    }
    // feature-x is hidden from bob: its tip answers with exactly the
    // visible refs that contain it.
    let fx = tip(m, "fixtures/alpha", "refs/heads/feature-x");
    let want: Vec<String> = git_contains(&alpha.mirror_path, &fx)
        .into_iter()
        .filter(|r| bob_sees("fixtures/alpha", r))
        .collect();
    assert_eq!(contains_names(&bob, "bob", "fixtures/alpha", &fx), want);
}

/// An index whose sparse weight table could derive from the served corpus
/// is refused; trigram, the shipped table and the hashed control open.
#[test]
fn snapshot_refuses_a_corpus_trained_weight_table() {
    use lanternfish_index::scheme::AnyScheme;
    use lanternfish_index::sparse::{SparseScheme, WeightTable};
    let f = fixture();
    let m = &f.full.manifest;
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let shipped = WeightTable::default_trained().unwrap();
    let trained = WeightTable::from_weights(
        shipped.weights().iter().map(|w| w ^ 1).collect(),
        "trained on the deployment",
    )
    .unwrap();
    for (name, table, len, accept) in [
        ("shipped", shipped.clone(), 16, true),
        ("shipped-8", shipped, 8, true),
        ("hashed", WeightTable::hashed(), 16, true),
        ("trained", trained, 16, false),
    ] {
        let idx = dir.path().join(name);
        std::fs::create_dir_all(&idx).unwrap();
        let scheme = AnyScheme::Sparse(SparseScheme::new(table, len).unwrap());
        SpikeEngine::with_scheme(scheme, lanternfish_core::SkipRules::LEGACY_D2)
            .index(m, &idx)
            .unwrap();
        let r = SpikeSnapshot::open(m, &idx, 1);
        assert_eq!(r.is_ok(), accept, "{name}: {:?}", r.err());
        if let Err(e) = r {
            assert!(format!("{e:#}").contains("shipped default"), "{e:#}");
        }
    }
}

// ------------------------------------------ path-only skips (LOW 1, §17.2)

/// `(reason, repo, ref) -> count` of a response's path-only skips.
fn path_only(env: &Value) -> std::collections::BTreeMap<(String, String, String), u64> {
    let mut out = std::collections::BTreeMap::new();
    for sk in env["skipped"].as_array().unwrap() {
        let reason = sk["reason"].as_str().unwrap();
        if lanternfish_server::meta::is_path_only(reason) {
            out.insert(
                (
                    reason.to_string(),
                    sk["scope"]["repo"].as_str().unwrap().to_string(),
                    sk["scope"]["ref"].as_str().unwrap().to_string(),
                ),
                sk["count"].as_u64().unwrap(),
            );
        }
    }
    out
}

/// The same counts from `glob` (the path-listing truth).
fn glob_path_only(
    c: &Core,
    who: &str,
    pattern: &str,
    refs: &Value,
    keep: impl Fn(&str) -> bool,
) -> std::collections::BTreeMap<(String, String, String), u64> {
    let mut a = json!({"pattern": pattern, "k": 10_000});
    if !refs.is_null() {
        a["refs"] = refs.clone();
    }
    let g = call(c, who, "glob", &a);
    let mut out = std::collections::BTreeMap::new();
    for r in ok(&g)["results"].as_array().unwrap() {
        if r["searchable"] == json!(false) && keep(r["path"].as_str().unwrap()) {
            *out.entry((
                r["reason"].as_str().unwrap().to_string(),
                r["repo"].as_str().unwrap().to_string(),
                r["ref"].as_str().unwrap().to_string(),
            ))
            .or_default() += 1;
        }
    }
    out
}

#[test]
fn path_only_files_are_skipped_entries_under_a_path_predicate() {
    let f = fixture();
    let c = all_visible(&f.full.snap);
    // A scope holding only a large file: no results, complete, one skip.
    let v = call(
        &c,
        "alice",
        "search_code",
        &json!({"query": "x", "scope": {"repos": ["fixtures/edge"], "path": "too_large.txt"}}),
    );
    let env = ok(&v);
    assert_eq!(env["results"], json!([]), "{env}");
    assert_eq!(env["complete"], json!(true), "{env}");
    assert!(env.get("skipped_hint").is_none(), "{env}");
    let want: std::collections::BTreeMap<_, _> = [(
        (
            "file_too_large".to_string(),
            "fixtures/edge".to_string(),
            "refs/heads/main".to_string(),
        ),
        1,
    )]
    .into();
    assert_eq!(path_only(env), want, "{env}");
    assert!(
        v["text"]
            .as_str()
            .unwrap()
            .contains("skipped: file_too_large fixtures/edge@refs/heads/main (1)"),
        "{}",
        v["text"]
    );

    // scope.path: equal to glob's path-only rows for the same glob, over
    // default branches and over every ref, in every mode.
    for pattern in ["**", "**/*.bin", "*", "vendor/**", "src/**", "nope/**"] {
        for refs in [Value::Null, json!(["refs/**"])] {
            let want = glob_path_only(&c, "alice", pattern, &refs, |_| true);
            for mode in ["matches", "files", "repo_counts"] {
                let mut a = json!({"query": "e", "mode": mode, "scope": {"path": pattern}});
                if mode != "repo_counts" {
                    a["k"] = Value::Null;
                }
                if !refs.is_null() {
                    a["refs"] = refs.clone();
                }
                let v = call(&c, "alice", "search_code", &a);
                let env = ok(&v);
                assert_eq!(path_only(env), want, "{pattern} {refs} {mode}");
                assert_eq!(env["complete"], json!(true), "{pattern} {refs} {mode}");
            }
        }
    }

    // file: and negated file: in zoekt syntax, against glob "**" filtered
    // by the same byte regex.
    for (q, keep) in [
        (
            r"file:\.bin$ e",
            (|p: &str| p.ends_with(".bin")) as fn(&str) -> bool,
        ),
        (r"-file:\.bin$ e", |p: &str| !p.ends_with(".bin")),
        (r"file:^vendor/ e", |p: &str| p.starts_with("vendor/")),
    ] {
        let want = glob_path_only(&c, "alice", "**", &json!(["refs/**"]), keep);
        let v = call(
            &c,
            "alice",
            "search_code",
            &json!({"query": q, "syntax": "zoekt", "refs": ["refs/**"], "k": null}),
        );
        assert_eq!(path_only(ok(&v)), want, "{q}");
        assert!(
            !want.is_empty() || q.starts_with("file:^vendor"),
            "{q}: vacuous"
        );
    }

    // lang: is a path predicate too: only files of that language count.
    let v = call(
        &c,
        "alice",
        "search_code",
        &json!({"query": "lang:go e", "syntax": "zoekt", "refs": ["refs/**"], "k": null}),
    );
    let want = glob_path_only(&c, "alice", "**/*.go", &json!(["refs/**"]), |_| true);
    assert_eq!(path_only(ok(&v)), want);

    // No path predicate (R114 stage B): the generation's stored per-ref
    // counts, equal to what a listing of every path gives, and no hint.
    let v = call(
        &c,
        "alice",
        "search_code",
        &json!({"query": "e", "refs": ["refs/**"], "k": null}),
    );
    let env = ok(&v);
    let want = glob_path_only(&c, "alice", "**", &json!(["refs/**"]), |_| true);
    assert!(!want.is_empty());
    assert_eq!(path_only(env), want, "{env}");
    assert!(env.get("skipped_hint").is_none(), "{env}");
    assert!(
        !v["text"]
            .as_str()
            .unwrap()
            .contains("note: path-only files")
    );
    // A scope with no refs gets no hint (a rule on the request's scope).
    let v = call(
        &c,
        "alice",
        "search_code",
        &json!({"query": "e", "refs": ["no-such-ref"]}),
    );
    assert!(ok(&v).get("skipped_hint").is_none(), "{v}");
    // Other tools never carry it.
    let v = call(&c, "alice", "glob", &json!({"pattern": "**"}));
    assert!(ok(&v).get("skipped_hint").is_none());
}

#[test]
fn path_only_listing_is_budgeted_by_entries() {
    let f = fixture();
    let all = all_visible(&f.full.snap);
    let full = call(
        &all,
        "alice",
        "search_code",
        &json!({"query": "e", "scope": {"path": "**"}, "refs": ["refs/**"], "k": null}),
    );
    let full_rows = ok(&full)["results"].clone();
    let tight = core(
        &f.full.snap,
        Arc::new(AllVisible::new(clock().now())),
        Budgets {
            listing_entries: 1,
            ..Budgets::default()
        },
    );
    let v = call(
        &tight,
        "alice",
        "search_code",
        &json!({"query": "e", "scope": {"path": "**"}, "refs": ["refs/**"], "k": null}),
    );
    let env = ok(&v);
    // The content answer is unchanged; the listing shortfall is reported.
    assert_eq!(env["results"], full_rows);
    assert_eq!(env["complete"], json!(false), "{env}");
    assert_eq!(env["truncation_reason"]["kind"], "budget", "{env}");
    assert!(path_only(env).is_empty(), "{env}");
    let budget: Vec<&Value> = env["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["reason"] == "budget")
        .collect();
    let refs: usize = f.full.manifest.repos.iter().map(|r| r.refs.len()).sum();
    assert_eq!(
        budget.len(),
        refs.min(lanternfish_server::meta::MAX_SKIPPED),
        "{env}"
    );
}

/// A [`TreeSource`] that records every `contains` call.
#[derive(Debug, Default)]
struct RecordingTrees {
    inner: lanternfish_server::trees::MirrorTrees,
    calls: std::sync::Mutex<Vec<(String, Vec<String>)>>,
}

impl lanternfish_server::trees::TreeSource for RecordingTrees {
    fn list(
        &self,
        repo: &lanternfish_server::snapshot::RepoInfo,
        tree: &str,
        rules: &lanternfish_core::SkipRules,
        indexed: &dyn Fn(&str) -> bool,
    ) -> anyhow::Result<Arc<lanternfish_server::trees::TreeListing>> {
        self.inner.list(repo, tree, rules, indexed)
    }

    fn read_blob(
        &self,
        repo: &lanternfish_server::snapshot::RepoInfo,
        oid: &str,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        self.inner.read_blob(repo, oid)
    }

    fn contains(
        &self,
        repo: &lanternfish_server::snapshot::RepoInfo,
        commit: &str,
        tips: &[&str],
        cancel: &CancelToken,
    ) -> anyhow::Result<Vec<Option<bool>>> {
        self.calls.lock().unwrap().push((
            repo.id.clone(),
            tips.iter().map(|t| t.to_string()).collect(),
        ));
        self.inner.contains(repo, commit, tips, cancel)
    }
}

/// The `contains_commit` cost contract (design §4.3), seen from the seam:
/// whatever the id is (a hidden-only tip, absent, a root tree, a blob, a
/// tag object, a visible non-tip ancestor), `list_refs` makes exactly one
/// `contains` call over the same visible tips. The only difference allowed
/// is the short-circuit of a visible ref whose tip *is* the id, which
/// depends on visible data alone.
#[test]
fn contains_commit_probes_the_same_visible_tips_for_any_id() {
    let f = fixture();
    let m = &f.full.manifest;
    let alpha = repo_entry(m, "fixtures/alpha");
    let rec = Arc::new(RecordingTrees::default());
    let v = RefSetVisibility::from_rules([("bob", BOB)], clock().now()).unwrap();
    let c = Core::with_config(
        Arc::new(StaticSource::new(f.full.snap.clone())),
        Arc::new(v),
        clock(),
        CoreConfig {
            trees: Some(rec.clone()),
            ..Default::default()
        },
    );
    let visible_tips: Vec<String> = alpha
        .refs
        .iter()
        .filter(|r| bob_sees("fixtures/alpha", &r.name))
        .map(|r| r.commit.clone())
        .collect();
    let rev = |spec: &str| {
        let out = git_cmd(&alpha.mirror_path)
            .args(["rev-parse", "--verify", "--quiet", spec])
            .output()
            .unwrap();
        assert!(out.status.success(), "{spec}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    let main = tip(m, "fixtures/alpha", "refs/heads/main");
    let tag_body =
        format!("object {main}\ntype commit\ntag cost-1\ntagger T <t@example.test> 0 +0000\n\nx\n");
    let mut cmd = git_cmd(&alpha.mirror_path);
    cmd.args(["hash-object", "-t", "tag", "-w", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    {
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(tag_body.as_bytes())
            .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let tag = String::from_utf8(out.stdout).unwrap().trim().to_string();
    let ids = [
        (
            "hidden-only tip",
            tip(m, "fixtures/alpha", "refs/heads/feature-x"),
        ),
        (
            "absent",
            "0123456789abcdef0123456789abcdef01234567".to_string(),
        ),
        ("root tree", alpha.refs[0].root_tree.clone()),
        ("blob", rev("refs/heads/main:README.md")),
        ("tag object", tag),
        ("visible ancestor", rev("refs/heads/main^")),
        ("visible tip", main.clone()),
    ];
    for (what, id) in &ids {
        rec.calls.lock().unwrap().clear();
        let v = call(
            &c,
            "bob",
            "list_refs",
            &json!({"repo": "fixtures/alpha", "contains_commit": id}),
        );
        ok(&v);
        let calls = rec.calls.lock().unwrap().clone();
        let mut want: Vec<String> = visible_tips.iter().filter(|t| *t != id).cloned().collect();
        want.sort();
        assert_eq!(calls.len(), 1, "{what}: {calls:?}");
        let mut got = calls[0].1.clone();
        got.sort();
        assert_eq!(calls[0].0, "fixtures/alpha");
        assert_eq!(got, want, "{what}: only visible tips, the same for any id");
    }
}

/// A walk of the history that was stopped is said, never "no ref has it",
/// in the same words whatever the id is.
#[test]
fn a_stopped_history_walk_is_disclosed_alike_for_every_id() {
    let f = fixture();
    let m = &f.full.manifest;
    let alpha = repo_entry(m, "fixtures/alpha");
    let bob = RefSetVisibility::from_rules([("bob", BOB)], clock().now()).unwrap();
    let c = Core::with_config(
        Arc::new(StaticSource::new(f.full.snap.clone())),
        Arc::new(bob),
        clock(),
        CoreConfig {
            trees: Some(Arc::new(FailingTrees {
                walk_stops: true,
                ..Default::default()
            })),
            ..Default::default()
        },
    );
    let ask = |tool: &str, a: Value, id: &str| {
        let v = call(&c, "bob", tool, &a);
        v.to_string().replace(id, "ID")
    };
    let of = |id: &str| {
        let refs = json!({"repo": "fixtures/alpha", "contains_commit": id});
        let cmp = json!({"repo": "fixtures/alpha", "base": id, "head": "main"});
        (
            ask("list_refs", refs, id),
            ask("compare_revisions", cmp, id),
        )
    };
    let absent = of("0123456789abcdef0123456789abcdef01234567");
    for id in [
        &tip(m, "fixtures/alpha", "refs/heads/feature-x"),
        &alpha.refs[0].root_tree,
    ] {
        assert_eq!(of(id), absent, "{id}");
    }
    let v: Value = serde_json::from_str(&absent.0).unwrap();
    let env = ok(&v);
    assert_eq!(env["complete"], json!(false), "{env}");
    assert_eq!(env["results"]["refs"], json!([]), "{env}");
    let budget = env["skipped"].as_array().unwrap();
    let budget = budget.iter().find(|s| s["reason"] == json!("budget"));
    let budget = budget.unwrap_or_else(|| panic!("{env}"));
    assert_eq!(budget["scope"]["repo"], json!("fixtures/alpha"));
    let visible = alpha.refs.iter();
    let visible = visible.filter(|r| bob_sees("fixtures/alpha", &r.name));
    assert_eq!(budget["count"], json!(visible.count()));
    assert!(absent.1.contains("may be there"), "{}", absent.1);

    // A visible tip needs no walk; the other refs stay open.
    let main = tip(m, "fixtures/alpha", "refs/heads/main");
    let a = json!({"repo": "fixtures/alpha", "contains_commit": main});
    let v = call(&c, "bob", "list_refs", &a);
    let env = ok(&v);
    assert_eq!(env["complete"], json!(false), "{env}");
    assert!(!env["results"]["refs"].as_array().unwrap().is_empty());
}

/// R107: a file at a non-UTF-8 path cannot be named in an answer, and its
/// content is never indexed. When its content matches the query, the
/// answer must say so (`non_utf8_path`, `complete: false`), never be a
/// silent complete miss. The fixture's `fixtures/edge@refs/heads/main`
/// holds `bad-\xff.txt` with `NON_UTF8_PATH_MARKER`.
#[test]
fn a_matching_non_utf8_path_is_never_a_silent_miss() {
    let f = fixture();
    let c = all_visible(&f.full.snap);
    let non_utf8 = |env: &Value| -> Vec<(String, String, u64)> {
        env["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["reason"] == "non_utf8_path")
            .map(|s| {
                (
                    s["scope"]["repo"].as_str().unwrap().to_string(),
                    s["scope"]["ref"].as_str().unwrap().to_string(),
                    s["count"].as_u64().unwrap(),
                )
            })
            .collect()
    };
    let want = vec![(
        "fixtures/edge".to_string(),
        "refs/heads/main".to_string(),
        1,
    )];
    for scope in [
        json!({"repos": ["fixtures/edge"]}),
        json!({"repos": ["fixtures/edge"], "path": "**"}),
        json!({}),
    ] {
        let v = call(
            &c,
            "alice",
            "search_code",
            &json!({"query": "NON_UTF8_PATH_MARKER", "scope": scope}),
        );
        let env = ok(&v);
        assert_eq!(env["results"], json!([]), "{scope}: {env}");
        assert_eq!(non_utf8(env), want, "{scope}: {env}");
        assert_eq!(env["complete"], json!(false), "{scope}: {env}");
    }
}

/// R107: a non-UTF-8 file whose content does not match changes nothing,
/// and without a path predicate the check is bounded by the listing
/// budget: past it the answer is a `budget` incomplete, never a silent
/// complete.
#[test]
fn non_utf8_checks_change_nothing_for_other_queries_and_respect_the_listing_budget() {
    let f = fixture();
    let c = all_visible(&f.full.snap);
    for q in ["SPACE_PATH_MARKER", "EXEC_MARKER", "nothing matches this"] {
        let v = call(
            &c,
            "alice",
            "search_code",
            &json!({"query": q, "refs": ["refs/**"], "k": null}),
        );
        let env = ok(&v);
        assert_eq!(env["complete"], json!(true), "{q}: {env}");
        // Only the stored path-only counts (R114 stage B).
        assert!(
            env["skipped"]
                .as_array()
                .unwrap()
                .iter()
                .all(|s| { lanternfish_server::meta::is_path_only(s["reason"].as_str().unwrap()) }),
            "{q}: {env}"
        );
    }
    let tight = core(
        &f.full.snap,
        Arc::new(AllVisible::new(clock().now())),
        Budgets {
            listing_entries: 1,
            ..Budgets::default()
        },
    );
    let v = call(
        &tight,
        "alice",
        "search_code",
        &json!({"query": "SPACE_PATH_MARKER", "refs": ["refs/**"], "k": null}),
    );
    let env = ok(&v);
    assert_eq!(env["complete"], json!(false), "{env}");
    assert_eq!(env["truncation_reason"]["kind"], json!("budget"), "{env}");
    assert!(
        env["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["reason"] == "budget"),
        "{env}"
    );
    // The rows themselves are unchanged.
    let full = call(
        &c,
        "alice",
        "search_code",
        &json!({"query": "SPACE_PATH_MARKER", "refs": ["refs/**"], "k": null}),
    );
    assert_eq!(env["results"], ok(&full)["results"]);
}

/// `(reason, repo, ref)` of every `skipped[]` entry with `reason`.
fn entries_of(env: &Value, reason: &str) -> Vec<(String, String)> {
    env["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["reason"] == reason)
        .map(|s| {
            (
                s["scope"]["repo"].as_str().unwrap().to_string(),
                s["scope"]["ref"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

/// Two repos with distinct trees, no file at a non-UTF-8 path, and
/// `h/acme/same` with three refs sharing one tree. With `stored` false the
/// index's per-ref skip counts are removed, as an index written before
/// R114 stage B: the generation then has none (unknown).
fn shared_tree_corpus(dir: &Path, stored: bool) -> Arc<dyn IndexSnapshot> {
    let files = |a: &str| -> corpus::Files {
        vec![
            ("a.txt", format!("{a} one\n")),
            ("b.txt", "two\n".to_string()),
            ("c.txt", "three\n".to_string()),
        ]
    };
    let m = corpus::make_corpus(
        &dir.join("mirrors"),
        "shared",
        vec![
            (
                "h/acme/same",
                "main",
                vec![
                    ("main", files("same")),
                    ("dev", files("same")),
                    ("rel", files("same")),
                ],
            ),
            ("h/acme/zother", "main", vec![("main", files("other"))]),
        ],
    );
    let snap = corpus::build_index(&m, &dir.join("idx"));
    if stored {
        snap
    } else {
        Arc::new(NoCounts(snap))
    }
}

/// A snapshot as a generation without per-ref skip counts reads (an index
/// written before R114 stage B): everything delegated but
/// `ref_skip_counts`, left at the trait's `None` (unknown).
#[derive(Debug)]
struct NoCounts(Arc<dyn IndexSnapshot>);

impl IndexSnapshot for NoCounts {
    fn internal_generation(&self) -> u64 {
        self.0.internal_generation()
    }
    fn content_rules(&self) -> &lanternfish_core::SkipRules {
        self.0.content_rules()
    }
    fn repos(&self) -> &[RepoInfo] {
        self.0.repos()
    }
    fn refs(&self) -> &[lanternfish_server::snapshot::RefInfo] {
        self.0.refs()
    }
    fn repo_by_id(&self, id: &str) -> Option<u32> {
        self.0.repo_by_id(id)
    }
    fn ref_by_name(&self, repo: u32, full: &str) -> Option<u32> {
        self.0.ref_by_name(repo, full)
    }
    fn plan(
        &self,
        q: &lanternfish_core::Query,
    ) -> anyhow::Result<lanternfish_server::snapshot::Plan> {
        self.0.plan(q)
    }
    fn docs_of_refs(
        &self,
        refs: &roaring::RoaringBitmap,
    ) -> anyhow::Result<Arc<roaring::RoaringBitmap>> {
        self.0.docs_of_refs(refs)
    }
    fn content(&self, doc: lanternfish_server::snapshot::DocId) -> anyhow::Result<&[u8]> {
        self.0.content(doc)
    }
    fn content_len(&self, doc: lanternfish_server::snapshot::DocId) -> anyhow::Result<u64> {
        self.0.content_len(doc)
    }
    fn expander(&self) -> anyhow::Result<Box<dyn lanternfish_server::snapshot::OccExpander + '_>> {
        self.0.expander()
    }
    fn path(&self, path_id: u32) -> anyhow::Result<&str> {
        self.0.path(path_id)
    }
    fn group_order_key(
        &self,
        occ: lanternfish_server::snapshot::Occ,
    ) -> anyhow::Result<(u32, u32)> {
        self.0.group_order_key(occ)
    }
    fn blob_key(
        &self,
        doc: lanternfish_server::snapshot::DocId,
    ) -> anyhow::Result<lanternfish_core::BlobKey> {
        self.0.blob_key(doc)
    }
    fn doc_of_blob(
        &self,
        key: &lanternfish_core::BlobKey,
    ) -> Option<lanternfish_server::snapshot::DocId> {
        self.0.doc_of_blob(key)
    }
    fn lookup(
        &self,
        ref_id: u32,
        path: &str,
    ) -> anyhow::Result<Option<lanternfish_server::snapshot::DocId>> {
        self.0.lookup(ref_id, path)
    }
    fn provenance(&self) -> &str {
        self.0.provenance()
    }
}

/// R107 on R114 stage B: a path-less search lists a ref's tree only when
/// its stored `non_utf8_path` count is non-zero or unknown. Refs with a
/// stored count of 0 cost no listing, so a broad search over them stays
/// complete under any listing budget; without stored counts the listing
/// and its budget apply as before.
#[test]
fn refs_without_non_utf8_files_are_not_listed() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let a = json!({"query": "one", "refs": ["refs/**"], "k": null});
    let tight = Budgets {
        listing_entries: 1,
        ..Budgets::default()
    };
    let snap = shared_tree_corpus(&dir.path().join("stored"), true);
    let c = core(&snap, Arc::new(AllVisible::new(clock().now())), tight);
    let v = call(&c, "alice", "search_code", &a);
    let env = ok(&v);
    assert_eq!(env["complete"], json!(true), "{env}");
    assert_eq!(env["skipped"], json!([]), "{env}");
    assert_eq!(env["results"].as_array().unwrap().len(), 4, "{env}");
    // Unknown counts: listed, and the budget cuts.
    let snap = shared_tree_corpus(&dir.path().join("unknown"), false);
    let c = core(&snap, Arc::new(AllVisible::new(clock().now())), tight);
    let v = call(&c, "alice", "search_code", &a);
    let env = ok(&v);
    assert_eq!(env["complete"], json!(false), "{env}");
    assert_eq!(env["truncation_reason"]["kind"], "budget", "{env}");
}

/// R107 (review H1): the listing budget is charged once per distinct
/// `(repo, tree)`, as the listings are cached: three refs sharing one
/// tree cost one tree's entries, so a path-less search over them stays
/// complete with the budget at one tree's size; a second, different tree
/// is still charged and cut. On an index without stored counts, so every
/// ref is listed (R114's gate skips refs with none).
#[test]
fn refs_sharing_a_tree_are_charged_once() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let snap = shared_tree_corpus(dir.path(), false);
    let c = core(
        &snap,
        Arc::new(AllVisible::new(clock().now())),
        Budgets {
            listing_entries: 3,
            ..Budgets::default()
        },
    );
    for scope in [
        json!({"repos": ["h/acme/same"]}),
        json!({"repos": ["h/acme/same"], "path": "**"}),
    ] {
        let v = call(
            &c,
            "alice",
            "search_code",
            &json!({"query": "one", "refs": ["refs/**"], "k": null, "scope": scope}),
        );
        let env = ok(&v);
        assert_eq!(env["complete"], json!(true), "{scope}: {env}");
        assert_eq!(env["skipped"], json!([]), "{scope}: {env}");
        assert_eq!(env["results"].as_array().unwrap().len(), 3, "{env}");
    }
    // Two distinct trees: the second is past the budget.
    let v = call(
        &c,
        "alice",
        "search_code",
        &json!({"query": "one", "refs": ["refs/**"], "k": null}),
    );
    let env = ok(&v);
    assert_eq!(env["complete"], json!(false), "{env}");
    assert_eq!(env["truncation_reason"]["kind"], "budget", "{env}");
    assert_eq!(
        entries_of(env, "budget"),
        vec![("h/acme/zother".to_string(), "refs/heads/main".to_string())],
        "{env}"
    );
}

/// [`MirrorTrees`] whose listings of `list_fails` and blob reads of
/// `read_fails` fail (a pruned commit, an unreadable mirror).
#[derive(Debug, Default)]
struct FailingTrees {
    inner: MirrorTrees,
    list_fails: &'static str,
    read_fails: &'static str,
    /// A repository whose trees are over the bound of a listing.
    too_large: &'static str,
    /// A walk of the history is stopped before it finds anything.
    walk_stops: bool,
}

impl TreeSource for FailingTrees {
    fn list(
        &self,
        repo: &RepoInfo,
        tree: &str,
        rules: &lanternfish_core::SkipRules,
        indexed: &dyn Fn(&str) -> bool,
    ) -> anyhow::Result<Arc<TreeListing>> {
        if repo.id == self.list_fails {
            anyhow::bail!("listing failed (test)");
        }
        if repo.id == self.too_large {
            return Err(NotListed("test").into());
        }
        self.inner.list(repo, tree, rules, indexed)
    }
    fn find(
        &self,
        repo: &RepoInfo,
        tree: &str,
        path: &str,
        rules: &lanternfish_core::SkipRules,
        indexed: &dyn Fn(&str) -> bool,
    ) -> anyhow::Result<Option<TreeItem>> {
        self.inner.find(repo, tree, path, rules, indexed)
    }
    fn read_blob(&self, repo: &RepoInfo, oid: &str) -> anyhow::Result<Option<Vec<u8>>> {
        if repo.id == self.read_fails {
            anyhow::bail!("read failed (test)");
        }
        self.inner.read_blob(repo, oid)
    }
    fn contains(
        &self,
        repo: &RepoInfo,
        commit: &str,
        tips: &[&str],
        cancel: &lanternfish_server::admission::CancelToken,
    ) -> anyhow::Result<Vec<Option<bool>>> {
        if self.walk_stops {
            return Ok(vec![None; tips.len()]);
        }
        self.inner.contains(repo, commit, tips, cancel)
    }
}

/// R107 (review M1): a tree listing or blob read that fails while the
/// non-UTF-8 (and path-only) check runs is a disclosed `tree_unavailable`
/// shortfall for that ref, with every row kept, never an internal error.
#[test]
fn a_failing_tree_listing_is_a_disclosed_shortfall() {
    let f = fixture();
    // Without stored counts (an older generation) every ref is listed;
    // with them a path-less check lists only refs holding files at
    // non-UTF-8 paths (R114 gate), so vendorer's listing is not needed.
    let unknown: Arc<dyn IndexSnapshot> = Arc::new(NoCounts(f.full.snap.clone()));
    let with = |trees: FailingTrees| {
        Core::with_config(
            Arc::new(StaticSource::new(unknown.clone())),
            Arc::new(AllVisible::new(clock().now())),
            clock(),
            CoreConfig {
                trees: Some(Arc::new(trees)),
                ..Default::default()
            },
        )
    };
    let failing = with(FailingTrees {
        list_fails: "fixtures/vendorer",
        ..Default::default()
    });
    let plain = all_visible(&f.full.snap);
    let vendorer: Vec<(String, String)> = f
        .full
        .manifest
        .repos
        .iter()
        .filter(|r| r.repo_id == "fixtures/vendorer")
        .flat_map(|r| r.refs.iter().map(|x| (r.repo_id.clone(), x.name.clone())))
        .collect();
    assert!(!vendorer.is_empty());
    for scope in [json!({}), json!({"path": "**"})] {
        let a = json!({"query": "func", "refs": ["refs/**"], "k": null, "scope": scope});
        let want = call(&plain, "alice", "search_code", &a);
        let got = call(&failing, "alice", "search_code", &a);
        let (want, env) = (ok(&want), ok(&got));
        assert_eq!(env["results"], want["results"], "{scope}");
        assert_eq!(env["complete"], json!(false), "{scope}: {env}");
        assert_eq!(
            entries_of(env, "tree_unavailable"),
            vendorer,
            "{scope}: {env}"
        );
    }
    // With stored counts a path-less search does not list vendorer (no
    // file at a non-UTF-8 path), so its failing listing changes nothing.
    let stored = Core::with_config(
        Arc::new(StaticSource::new(f.full.snap.clone())),
        Arc::new(AllVisible::new(clock().now())),
        clock(),
        CoreConfig {
            trees: Some(Arc::new(FailingTrees {
                list_fails: "fixtures/vendorer",
                ..Default::default()
            })),
            ..Default::default()
        },
    );
    let a = json!({"query": "func", "refs": ["refs/**"], "k": null});
    let (want, got) = (
        call(&plain, "alice", "search_code", &a),
        call(&stored, "alice", "search_code", &a),
    );
    assert_eq!(ok(&got)["results"], ok(&want)["results"]);
    assert_eq!(ok(&got)["skipped"], ok(&want)["skipped"]);
    assert_eq!(ok(&got)["complete"], ok(&want)["complete"]);
    // A failing blob read of edge's file at a non-UTF-8 path.
    let failing = with(FailingTrees {
        read_fails: "fixtures/edge",
        ..Default::default()
    });
    let a = json!({"query": "NON_UTF8_PATH_MARKER", "scope": {"repos": ["fixtures/edge"]}});
    let v = call(&failing, "alice", "search_code", &a);
    let env = ok(&v);
    assert_eq!(env["complete"], json!(false), "{env}");
    assert_eq!(
        entries_of(env, "tree_unavailable"),
        vec![("fixtures/edge".to_string(), "refs/heads/main".to_string())],
        "{env}"
    );
}

/// A tree too large to list is a `budget` entry for its ref: the other
/// repositories are answered as before, and a call for one known path of
/// that ref is answered in full.
#[test]
fn a_tree_too_large_to_list_is_disclosed_and_stops_nothing_else() {
    const BIG: &str = "fixtures/vendorer";
    let f = fixture();
    let plain = all_visible(&f.full.snap);
    let capped = Core::with_config(
        Arc::new(StaticSource::new(f.full.snap.clone())),
        Arc::new(AllVisible::new(clock().now())),
        clock(),
        CoreConfig {
            trees: Some(Arc::new(FailingTrees {
                too_large: BIG,
                ..Default::default()
            })),
            ..Default::default()
        },
    );
    // Without the snapshot tokens, which are each core's own.
    let run = |c: &Core, tool: &str, a: &Value| {
        let v = call(c, "alice", tool, a);
        match v["ok"]["snapshot"].as_str() {
            Some(s) => serde_json::from_str(&v.to_string().replace(s, "S")).unwrap(),
            None => v,
        }
    };
    let both = |tool: &str, a: &Value| {
        let want = run(&plain, tool, a);
        let got = run(&capped, tool, a);
        (want, got)
    };
    let of_big = |v: &Value| v["repo"] == json!(BIG);
    let glob = both("glob", &json!({"pattern": "**", "scope": {"repos": [BIG]}})).0;
    let path = ok(&glob)["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["kind"] == json!("file"))
        .expect("a file")["path"]
        .clone();

    // Over several repositories.
    let source = json!({"file": {"repo": "fixtures/alpha", "path": "src/http_client.go"}});
    for (tool, a) in [
        ("glob", json!({"pattern": "**/*.go"})),
        ("where_else", json!({"target": source})),
    ] {
        let (want, got) = both(tool, &a);
        let (want, env) = (ok(&want), ok(&got));
        // `where_else` has its rows one level down.
        let rows = |v: &Value| match &v["results"] {
            Value::Object(o) => o["occurrences"].clone(),
            r => r.clone(),
        };
        let all = rows(want);
        let rest: Vec<&Value> = all
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| !of_big(r))
            .collect();
        assert!(!rest.is_empty(), "{tool}: {want}");
        assert!(rest.len() < all.as_array().unwrap().len(), "{tool}: {want}");
        assert_eq!(json!(rest), rows(env), "{tool}: {env}");
        assert_eq!(env["complete"], json!(false), "{tool}: {env}");
        let refs = entries_of(env, "budget");
        assert!(!refs.is_empty(), "{tool}: {env}");
        assert!(refs.iter().all(|(r, _)| r == BIG), "{tool}: {env}");
    }

    // A search has all its rows, for they are not from the listing; the
    // files it cannot read are, so the ref is not known to be complete.
    let (want, got) = both(
        "search_code",
        &json!({"query": "func", "refs": ["refs/**"], "k": null, "scope": {"path": "**"}}),
    );
    let (want, env) = (ok(&want), ok(&got));
    assert_eq!(want["results"], env["results"]);
    assert!(entries_of(want, "budget").is_empty(), "{want}");
    assert_eq!(env["complete"], json!(false), "{env}");
    let refs = entries_of(env, "budget");
    assert!(!refs.is_empty(), "{env}");
    assert!(refs.iter().all(|(r, _)| r == BIG), "{env}");

    // The listing itself.
    let (_, got) = both("list_tree", &json!({"repo": BIG}));
    let env = ok(&got);
    assert_eq!(env["complete"], json!(false), "{env}");
    assert_eq!(entries_of(env, "budget").len(), 1, "{env}");
    let (want, got) = both("list_tree", &json!({"repo": BIG, "path": "no/such"}));
    assert_eq!(want, got);

    // One path, there or not.
    for path in [path, json!("no/such.go")] {
        for (tool, a) in [
            ("read_file", json!({"repo": BIG, "path": path})),
            (
                "where_else",
                json!({"target": {"file": {"repo": BIG, "path": path}},
                    "scope": {"repos": ["fixtures/alpha"]}}),
            ),
        ] {
            let (want, got) = both(tool, &a);
            assert_eq!(want, got, "{tool} {a}");
        }
    }
}

/// R107 (review M2): every cursor page reports the `non_utf8_path` entry
/// again, from the same pinned trees.
#[test]
fn every_cursor_page_reports_the_non_utf8_entry() {
    let f = fixture();
    let c = all_visible(&f.full.snap);
    let want = vec![("fixtures/edge".to_string(), "refs/heads/main".to_string())];
    let mut a = json!({"query": "e", "case_sensitive": false, "refs": ["refs/**"], "k": 2});
    let mut pages = 0;
    loop {
        let v = call(&c, "alice", "search_code", &a);
        let env = ok(&v);
        assert_eq!(
            entries_of(env, "non_utf8_path"),
            want,
            "page {pages}: {env}"
        );
        assert_eq!(env["complete"], json!(false), "{env}");
        pages += 1;
        match env.get("cursor") {
            Some(cur) if pages < 3 => a["cursor"] = cur.clone(),
            _ => break,
        }
    }
    assert!(pages >= 2, "a second page was followed");
}

/// R107 cost note: the extra tree listings of a broad search without a
/// path predicate, cold and then cached, on the fixture stand (10 refs).
/// Run by hand: `--run-ignored only`.
#[test]
#[ignore]
fn measure_non_utf8_listing_cost() {
    let f = fixture();
    let a = json!({"query": "e", "refs": ["refs/**"], "k": null});
    for round in 0..3 {
        let c = all_visible(&f.full.snap);
        let t = std::time::Instant::now();
        let _ = call(&c, "alice", "search_code", &a);
        let cold = t.elapsed();
        let t = std::time::Instant::now();
        for _ in 0..20 {
            let _ = call(&c, "alice", "search_code", &a);
        }
        let warm = t.elapsed() / 20;
        eprintln!("round {round}: first call {cold:?}, cached {warm:?}");
    }
}

/// R122 (absence audit A3): a named repo or ref the caller cannot see,
/// whether hidden or absent, makes the answer `complete: false` with its
/// `unknown_ref` entry, as `/api/search` already treats it (a 422). Hidden
/// equals absent byte for byte: each call on the full index with ACLs (A)
/// equals the same call on an index that holds only what the reader sees
/// (R).
#[test]
fn an_unknown_repo_or_ref_makes_the_answer_incomplete() {
    let f = fixture();
    let a = ref_sets(&f.full.snap, Budgets::default());
    for (who, restricted) in [("bob", f.bob()), ("carol", f.carol())] {
        let r = all_visible(&restricted.snap);
        let mut told = 0;
        for repo in ["fixtures/alpha-fork", "fixtures/nosuch"] {
            let scope = json!({"repos": [repo]});
            for (tool, args) in [
                ("search_code", json!({"query": "func", "scope": scope})),
                ("glob", json!({"pattern": "**", "scope": scope})),
                (
                    "where_else",
                    json!({"target": {"snippet": "package main\n"}, "scope": scope}),
                ),
            ] {
                told += check_unknown(&a, &r, who, tool, &args);
            }
        }
        for rf in ["refs/heads/feature-x", "refs/heads/nosuch"] {
            for (tool, args) in [
                ("search_code", json!({"query": "func", "refs": [rf]})),
                ("glob", json!({"pattern": "**", "refs": [rf]})),
                (
                    "where_else",
                    json!({"target": {"snippet": "package main\n"}, "refs": [rf]}),
                ),
            ] {
                told += check_unknown(&a, &r, who, tool, &args);
            }
        }
        // Every absent name and the hidden repo are told, on each tool.
        assert!(
            told >= 9,
            "{who}: only {told} answers named an unknown target"
        );
    }
}

/// The A and R answers are equal; `complete` is false exactly when an
/// `unknown_ref` entry is in `skipped[]`. Returns 1 when one is.
fn check_unknown(a: &Core, r: &Core, who: &str, tool: &str, args: &Value) -> usize {
    // Each core issues its own snapshot token: normalized one by one.
    let mut v = [call(a, who, tool, args), call(r, "anyone", tool, args)];
    for x in v.iter_mut() {
        normalize(std::slice::from_mut(x));
    }
    assert_eq!(
        v[0], v[1],
        "{who} {tool} {args}: hidden differs from absent"
    );
    let env = ok(&v[0]);
    let unknown = env["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["reason"] == "unknown_ref");
    if unknown {
        assert_eq!(env["complete"], json!(false), "{who} {tool} {args}: {env}");
    }
    usize::from(unknown)
}

/// R123 (absence audit A6): one repo, `h/raw`, whose main holds `ok.txt`
/// and two files at non-UTF-8 paths with the line `RAWMARK`:
/// `x-\xe2\x82.txt` (a cut three-byte sequence: one U+FFFD in a lossy
/// rendering, two bytes) and `\xc3\xa9-\xff.txt` (a valid two-byte `é`,
/// then an invalid byte). The paths are written with git's plumbing, as
/// some file systems refuse such names. Returns the snapshot, the
/// dependency graph (for `search_sets`, on the `full` arm) and the two
/// files' blob id.
fn raw_path_corpus(dir: &Path, paths: &[&[u8]]) -> (Arc<dyn IndexSnapshot>, PathBuf, String) {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let root = dir.join("mirrors");
    let mut m = corpus::make_corpus_bytes(
        &root,
        "raw",
        vec![(
            "h/raw",
            "main",
            vec![("main", vec![("ok.txt", b"plain\n".to_vec())])],
        )],
    );
    let mirror = root.join("h_raw.git");
    let index = dir.join("raw.index");
    let git = |args: &[&str], stdin: &[u8]| -> String {
        let mut c = Command::new("git")
            .current_dir(&mirror)
            .args(args)
            .env("GIT_INDEX_FILE", &index)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.test")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.test")
            .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(stdin).unwrap();
        let out = c.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    let blob = git(&["hash-object", "-w", "--stdin"], b"RAWMARK\n");
    git(&["read-tree", "refs/heads/main"], b"");
    let mut info = Vec::new();
    for path in paths {
        info.extend_from_slice(format!("100644 {blob}\t").as_bytes());
        info.extend_from_slice(path);
        info.push(0);
    }
    git(&["update-index", "-z", "--index-info"], &info);
    let tree = git(&["write-tree"], b"");
    let commit = git(
        &["commit-tree", &tree, "-p", "refs/heads/main", "-m", "raw"],
        b"",
    );
    git(&["update-ref", "refs/heads/main", &commit], b"");
    let rf = &mut m.repos[0].refs[0];
    rf.commit = commit;
    rf.root_tree = tree;
    let snap = corpus::build_index(&m, &dir.join("idx"));
    let graph = corpus::build_graph(&m, &dir.join("raw.db"));
    (snap, graph, blob)
}

/// The non-UTF-8 paths of [`a_glob_that_matches_raw_path_bytes_counts_the_path`].
const RAW_PATHS: &[&[u8]] = &[b"x-\xe2\x82.txt", b"\xc3\xa9-\xff.txt"];

/// R123 review LOW-1 (design decision): `caf\xe9.txt` is `café.txt` in
/// Latin-1. A glob naming the letter cannot be compared with a path of
/// unknown encoding, so the path is counted (`non_utf8_path`,
/// `complete: false`), never matched and never dropped.
#[test]
fn a_non_ascii_glob_counts_a_latin1_path() {
    let dir = tempfile::tempdir().unwrap();
    let (snap, _, _) = raw_path_corpus(dir.path(), &[b"caf\xe9.txt"]);
    let c = all_visible(&snap);
    for (pattern, want) in [("caf\u{e9}.txt", 1), ("**/caf\u{e9}*", 1), ("cafe.txt", 0)] {
        let v = call(&c, "alice", "glob", &json!({"pattern": pattern}));
        let env = ok(&v);
        let n: u64 = env["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["reason"] == "non_utf8_path")
            .map(|s| s["count"].as_u64().unwrap())
            .sum();
        assert_eq!(n, want, "{pattern}: {env}");
        assert_eq!(env["complete"], json!(want == 0), "{pattern}: {env}");
        assert_eq!(env["results"], json!([]), "{pattern}: {env}");
    }
}

/// R123 (absence audit A6): a glob that matches a non-UTF-8 path's bytes
/// but not its lossy rendering still counts that path (`non_utf8_path`,
/// `complete: false`): the count may be high, never low. The same for
/// `where_else`'s exact scan under `scope.path` and for a `search_sets`
/// path term, which must answer unknown, never a definite false.
#[test]
fn a_glob_that_matches_raw_path_bytes_counts_the_path() {
    let dir = tempfile::tempdir().unwrap();
    let (snap, graph, blob) = raw_path_corpus(dir.path(), RAW_PATHS);
    let c = all_visible(&snap);
    let counted = |env: &Value| -> u64 {
        env["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["reason"] == "non_utf8_path")
            .map(|s| s["count"].as_u64().unwrap())
            .sum()
    };
    // (pattern, files at non-UTF-8 paths it may match). R142 final B,
    // LOW-2: a pattern with `?` or a class counts every path that is not
    // UTF-8 (here both), whatever the readings say; R123's byte reading
    // still decides for `*` alone.
    for (pattern, want) in [
        ("x-??.txt", 2),
        ("??-?.txt", 2),
        ("x-?.txt", 2),
        ("y-??.txt", 2),
        ("**", 2),
        ("**/*.txt", 2),
        // `*` alone: the byte regex decides, and no reading ends in
        // `.go` (`*` takes any run of non-`/` bytes, so it never misses
        // a character reading).
        ("*.go", 0),
    ] {
        let v = call(&c, "alice", "glob", &json!({"pattern": pattern}));
        let env = ok(&v);
        assert_eq!(counted(env), want, "{pattern}: {env}");
        assert_eq!(env["complete"], json!(want == 0), "{pattern}: {env}");
    }
    // where_else exact, on the files' blob, under a path scope with `?`:
    // both files count (R142 final B, LOW-2).
    let v = call(
        &c,
        "alice",
        "where_else",
        &json!({"target": {"blob": blob}, "scope": {"path": "x-??.txt"}}),
    );
    let env = ok(&v);
    assert_eq!(counted(env), 2, "{env}");
    assert_eq!(env["complete"], json!(false), "{env}");
    // search_sets: `NOT P` over a path term only the byte reading matches
    // is unknown for h/raw, never a definite true.
    let full = Core::with_config(
        Arc::new(StaticSource::new(snap.clone())),
        Arc::new(AllVisible::new(clock().now())),
        clock(),
        CoreConfig {
            toolset: lanternfish_server::toolset::Toolset::new(
                lanternfish_server::toolset::Arm::Full,
                Some(lanternfish_server::deps::DepsDb::open(&graph).unwrap()),
            )
            .unwrap(),
            ..Default::default()
        },
    );
    let v = call(
        &full,
        "alice",
        "search_sets",
        &json!({"terms": {"P": {"path": "x-??.txt"}}, "expr": "NOT P"}),
    );
    let env = ok(&v);
    let repos = |k: &str| -> Vec<String> {
        env["results"][k]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["repo"].as_str().unwrap().to_string())
            .collect()
    };
    assert!(!repos("matched").contains(&"h/raw".to_string()), "{env}");
    assert!(repos("unknown").contains(&"h/raw".to_string()), "{env}");
}

/// R142 final B, LOW-2 (design decision, as A6: don't guess encodings;
/// disclose). `a\x83\x41.txt` is `aア.txt` in Shift-JIS, whose trail byte
/// 0x41 is ASCII `A`. `a?.txt` matches it under that reading (`?` takes
/// the one character), but neither the lossy rendering nor the byte regex
/// (`?` takes 0x83 alone, then `A` is not `.`). A path that is not UTF-8,
/// against a pattern with `?` or a bracket class, is counted
/// (`non_utf8_path`, `complete: false`). The glob tool, `where_else` under
/// `scope.path` and a `search_sets` path term all answer that way.
#[test]
fn a_wildcard_glob_counts_a_double_byte_path() {
    let dir = tempfile::tempdir().unwrap();
    let (snap, graph, blob) = raw_path_corpus(dir.path(), &[b"a\x83\x41.txt"]);
    let c = all_visible(&snap);
    let counted = |env: &Value| -> u64 {
        env["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["reason"] == "non_utf8_path")
            .map(|s| s["count"].as_u64().unwrap())
            .sum()
    };
    for (pattern, want) in [
        ("a?.txt", 1),
        ("a[!x].txt", 1),
        ("a[a-z].txt", 1),
        ("**/a?.txt", 1),
        // No `?` and no class: the byte regex decides.
        ("a*.txt", 1),
        ("b*.txt", 0),
        ("*.go", 0),
        ("a.txt", 0),
    ] {
        let v = call(&c, "alice", "glob", &json!({"pattern": pattern}));
        let env = ok(&v);
        assert_eq!(counted(env), want, "{pattern}: {env}");
        assert_eq!(env["complete"], json!(want == 0), "{pattern}: {env}");
    }
    let v = call(
        &c,
        "alice",
        "where_else",
        &json!({"target": {"blob": blob}, "scope": {"path": "a?.txt"}}),
    );
    let env = ok(&v);
    assert_eq!(counted(env), 1, "{env}");
    assert_eq!(env["complete"], json!(false), "{env}");
    let full = Core::with_config(
        Arc::new(StaticSource::new(snap.clone())),
        Arc::new(AllVisible::new(clock().now())),
        clock(),
        CoreConfig {
            toolset: lanternfish_server::toolset::Toolset::new(
                lanternfish_server::toolset::Arm::Full,
                Some(lanternfish_server::deps::DepsDb::open(&graph).unwrap()),
            )
            .unwrap(),
            ..Default::default()
        },
    );
    let v = call(
        &full,
        "alice",
        "search_sets",
        &json!({"terms": {"P": {"path": "a?.txt"}}, "expr": "NOT P"}),
    );
    let env = ok(&v);
    let repos = |k: &str| -> Vec<String> {
        env["results"][k]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["repo"].as_str().unwrap().to_string())
            .collect()
    };
    assert!(!repos("matched").contains(&"h/raw".to_string()), "{env}");
    assert!(repos("unknown").contains(&"h/raw".to_string()), "{env}");
}

/// One path is read by itself: no listing of the whole tree is made for
/// it, or waited for.
#[test]
fn a_path_is_read_without_listing_its_tree() {
    const REPO: &str = "fixtures/alpha";
    let f = fixture();
    let plain = all_visible(&f.full.snap);
    let unlisted = Core::with_config(
        Arc::new(StaticSource::new(f.full.snap.clone())),
        Arc::new(AllVisible::new(clock().now())),
        clock(),
        CoreConfig {
            trees: Some(Arc::new(FailingTrees {
                list_fails: REPO,
                ..Default::default()
            })),
            ..Default::default()
        },
    );
    let at = json!({"repo": REPO, "path": "src/http_client.go"});
    for (tool, a) in [
        ("read_file", at.clone()),
        ("read_file", json!({"repo": REPO, "path": "src/none.go"})),
        ("read_file", json!({"repo": REPO, "path": "src"})),
        (
            "where_else",
            json!({"target": {"file": at}, "scope": {"repos": ["fixtures/vendorer"]}}),
        ),
        (
            "search_code",
            json!({"query": "func", "scope": {"repos": [REPO]}, "context": 2}),
        ),
    ] {
        let mut v = [&plain, &unlisted].map(|c| call(c, "alice", tool, &a));
        for v in &mut v {
            if let Some(o) = v["ok"].as_object_mut() {
                o.remove("snapshot");
                o.remove("cursor");
            }
            v["text"] = Value::Null;
        }
        assert_eq!(v[0], v[1], "{tool} {a}");
    }
}

/// `glob` stops at the listing budget and at the time budget, as the other
/// tools do: the refs not listed are named, those before them answered.
#[test]
fn a_glob_over_many_trees_is_cut_and_says_so() {
    let f = fixture();
    let a = json!({"pattern": "**", "refs": ["refs/**"], "k": 1000});
    let whole = call(&all_visible(&f.full.snap), "alice", "glob", &a);
    let whole = ok(&whole);
    let all = whole["results"].as_array().unwrap();
    assert_eq!(entries_of(whole, "budget"), vec![], "{whole}");
    let ref_of = |r: &Value| {
        let s = |k: &str| r[k].as_str().unwrap().to_string();
        (s("repo"), s("ref"))
    };
    let mut refs: Vec<(String, String)> = all.iter().map(ref_of).collect();
    refs.dedup();
    assert!(refs.is_sorted() && refs.len() > 4, "{refs:?}");

    let check = |v: &Value, why: &str| {
        let env = ok(v);
        assert_eq!(env["complete"], json!(false), "{env}");
        assert_eq!(env["truncation_reason"]["kind"], "budget", "{env}");
        let cut = entries_of(env, "budget");
        let kept = refs.len() - cut.len();
        assert_eq!(cut, refs[kept..], "{env}");
        assert!(env.to_string().contains(why), "{env}");
        let rows: Vec<&Value> = all
            .iter()
            .filter(|r| refs[..kept].contains(&ref_of(r)))
            .collect();
        assert_eq!(env["results"], json!(rows), "{env}");
        kept
    };
    // Trees are charged by their entries, a tree of two refs once.
    let budget = |listing_entries: u64| {
        let b = Budgets {
            listing_entries,
            ..Budgets::default()
        };
        let c = core(&f.full.snap, Arc::new(AllVisible::new(clock().now())), b);
        call(&c, "alice", "glob", &a)
    };
    assert_eq!(check(&budget(1), "listing budget"), 0);
    let some = check(&budget(20), "listing budget");
    assert!(0 < some && some < refs.len(), "{some}");
    assert_eq!(ok(&budget(4_000_000))["results"], whole["results"]);

    let c = all_visible(&f.full.snap);
    let user = Principal::user("alice");
    let run = |stop: CancelToken| tools::call(&c, &user, "glob", &a, stop);
    let late = run(CancelToken::deadline_after_checks(3)).unwrap();
    let kept = check(&json!({"ok": late.structured}), "time budget");
    assert!(0 < kept && kept < refs.len(), "{kept}");
    let stop = CancelToken::new();
    stop.cancel();
    let e = run(stop).unwrap_err().to_json();
    assert_eq!(e["error"]["code"], "cancelled", "{e}");
}

/// `glob` cut by `k` and then by the response size names both.
#[test]
fn glob_names_the_k_cut_under_a_cap_cut() {
    let f = fixture();
    let c = |response_bytes| {
        core(
            &f.full.snap,
            Arc::new(AllVisible::new(clock().now())),
            Budgets {
                response_bytes,
                ..Budgets::default()
            },
        )
    };
    let a = json!({"pattern": "**", "refs": ["refs/**"], "k": 5});
    let v = call(&c(400), "alice", "glob", &a);
    let e = ok(&v);
    assert!(e["results"].as_array().unwrap().len() < 5, "{v}");
    assert_eq!(e["truncation_reason"]["kind"], "cap", "{v}");
    assert_eq!(e["truncation_reason"]["also"], json!(["k_limit"]), "{v}");
    // No other `k` shows more: the hint names neither way.
    let hint = e["truncation_reason"]["hint"].as_str().unwrap();
    assert!(hint.contains("narrow the pattern"), "{hint}");
    assert!(
        !hint.contains("lower k") && !hint.contains("raise k"),
        "{hint}"
    );
    // The listing budget, then `k`, then the size: each is named.
    let short = |response_bytes, k: usize| {
        let b = Budgets {
            listing_entries: 20,
            response_bytes,
            ..Budgets::default()
        };
        let c = core(&f.full.snap, Arc::new(AllVisible::new(clock().now())), b);
        let a = json!({"pattern": "**", "refs": ["refs/**"], "k": k});
        let v = call(&c, "alice", "glob", &a);
        let t = ok(&v)["truncation_reason"].clone();
        assert_ne!(entries_of(ok(&v), "budget"), vec![], "{v}");
        (t["kind"].clone(), t["also"].clone())
    };
    let named = |kind: &str, also: Value| (json!(kind), also);
    assert_eq!(short(256 << 10, 1000), named("budget", Value::Null));
    assert_eq!(short(256 << 10, 5), named("budget", json!(["k_limit"])));
    assert_eq!(short(400, 1000), named("cap", json!(["budget"])));
    assert_eq!(short(400, 5), named("cap", json!(["k_limit", "budget"])));
    // One cut: no `also`.
    let v = call(&c(256 << 10), "alice", "glob", &a);
    assert_eq!(ok(&v)["truncation_reason"]["kind"], "k_limit", "{v}");
    assert!(ok(&v)["truncation_reason"].get("also").is_none(), "{v}");
    let a = json!({"pattern": "**", "refs": ["refs/**"], "k": 10000});
    let v = call(&c(400), "alice", "glob", &a);
    assert_eq!(ok(&v)["truncation_reason"]["kind"], "cap", "{v}");
    assert!(ok(&v)["truncation_reason"].get("also").is_none(), "{v}");
}

/// Paths with a line break, or a character that hides or reorders text,
/// stay on their row's line; the structured content holds them as they are,
/// and what a line shows leads back to the file.
#[test]
fn odd_paths_stay_on_their_line_and_can_be_asked_for() {
    const ODD: &[&str] = &[
        "a\nh/raw@main:b.txt",
        "d\u{2028}e/c.txt",
        "r\u{202e}s.txt",
        "snapshot: lfs1.x",
    ];
    let dir = tempfile::tempdir().unwrap();
    let raw: Vec<&[u8]> = ODD.iter().map(|p| p.as_bytes()).collect();
    let (snap, _, blob) = raw_path_corpus(dir.path(), &raw);
    let c = all_visible(&snap);
    for (tool, args, rows) in [
        ("glob", json!({"pattern": "**"}), 5),
        ("search_code", json!({"query": "RAWMARK"}), 4),
        (
            "search_code",
            json!({"query": "RAWMARK", "mode": "files"}),
            4,
        ),
        // The blob it was asked for is not repeated; the first line counts
        // the occurrences.
        ("where_else", json!({"target": {"blob": blob}}), 5),
        ("list_tree", json!({"repo": "h/raw"}), 6),
        ("read_file", json!({"repo": "h/raw", "path": ODD[1]}), 2),
    ] {
        let a = call(&c, "alice", tool, &args);
        assert!(!ok(&a)["results"].to_string().contains("U+"), "{tool}: {a}");
        let text = a["text"].as_str().unwrap();
        assert_eq!(text.lines().count(), rows + 1, "{tool}:\n{text}");
        let ours: Vec<&str> = text
            .lines()
            .filter(|l| l.starts_with("snapshot: "))
            .collect();
        assert_eq!(ours.len(), 1, "{tool}:\n{text}");
        assert!(!text.contains(['\u{2028}', '\u{202e}']), "{tool}:\n{text}");
        assert!(text.contains("U+"), "{tool}:\n{text}");
    }
    // As the agent guide says: the character for its escape, or `?` for a
    // control character, which no path argument takes.
    for p in &ODD[1..] {
        let a = call(
            &c,
            "alice",
            "read_file",
            &json!({"repo": "h/raw", "path": p}),
        );
        assert_eq!(ok(&a)["results"]["path"], json!(p));
    }
    let a = call(
        &c,
        "alice",
        "read_file",
        &json!({"repo": "h/raw", "path": ODD[0]}),
    );
    assert!(a.get("err").is_some(), "{a}");
    let a = call(
        &c,
        "alice",
        "glob",
        &json!({"pattern": "a?h/raw@main:b.txt"}),
    );
    assert_eq!(ok(&a)["results"][0]["path"], json!(ODD[0]));
}

/// Long paths of control characters, six bytes each as shown: a page of
/// `list_tree` and `search_code` ends where its text does, so the pages
/// hold every file once and no text is cut.
#[test]
fn pages_of_odd_paths_hold_every_file_once() {
    let dir = tempfile::tempdir().unwrap();
    let paths: Vec<String> = (0..150)
        .map(|i| format!("{}{i:03}.txt", "\u{7f}".repeat(80)))
        .collect();
    let raw: Vec<&[u8]> = paths.iter().map(|p| p.as_bytes()).collect();
    let (snap, _, _) = raw_path_corpus(dir.path(), &raw);
    let c = all_visible(&snap);
    for (tool, args, others) in [
        ("list_tree", json!({"repo": "h/raw"}), 1),
        ("search_code", json!({"query": "RAWMARK", "k": 1000}), 0),
        (
            "search_code",
            json!({"query": "RAWMARK", "mode": "files", "k": 1000}),
            0,
        ),
    ] {
        let mut ask = args.clone();
        let (mut got, mut shown) = (Vec::new(), 0);
        for page in 1.. {
            assert!(page < 20, "{tool}: no end");
            let a = call(&c, "alice", tool, &ask);
            let (env, text) = (ok(&a), a["text"].as_str().unwrap());
            assert!(!text.contains("text truncated"), "{tool} page {page}");
            let rows = env["results"].get("entries").unwrap_or(&env["results"]);
            for r in rows.as_array().unwrap() {
                got.push(r["path"].as_str().unwrap().to_string());
            }
            shown += text.lines().filter(|l| l.contains("U+007F")).count();
            let cursor = env["results"].get("cursor").or_else(|| env.get("cursor"));
            let Some(cursor) = cursor.and_then(Value::as_str) else {
                assert!(page > 1, "{tool}: one page, the case is gone");
                break;
            };
            ask["cursor"] = json!(cursor);
        }
        assert_eq!(got.len(), paths.len() + others, "{tool} {args}");
        assert_eq!(shown, paths.len(), "{tool} {args}: rows in the texts");
        got.sort();
        got.dedup();
        assert_eq!(
            got.len(),
            paths.len() + others,
            "{tool} {args}: a file twice"
        );
    }
}
