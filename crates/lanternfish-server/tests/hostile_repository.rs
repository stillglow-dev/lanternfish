//! A repository written to make answers large: names of 300,000 bytes,
//! names whose characters take six bytes each in JSON, one file with very
//! many matching lines. Every tool and every page keeps to the response
//! limit and says what it left out, and the pages of an answer together
//! give each row once.
#[path = "support/raw_repo.rs"]
mod raw_repo;
#[path = "support/web.rs"]
mod web;

use std::collections::BTreeSet;
use std::sync::Arc;

use lanternfish_core::git::child::LimitKind;
use lanternfish_core::glob::MAX_PATH_LEN;
use lanternfish_deps::parser::EcosystemParser;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::deps::DepsDb;
use lanternfish_server::diff::{MirrorDiff, RevisionDiff, TreeDiff};
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::RepoInfo;
use lanternfish_server::tools;
use lanternfish_server::toolset::{Arm, Toolset};
use raw_repo::{ENVELOPE_BYTES, PLAIN, REPO, Repo, answer, budget_entries, bytes, cursor_pages};
use serde_json::{Value, json};

/// Files with a name of 300,000 bytes.
const LONG: usize = 30;
/// Files with a name of control characters, short enough to be served.
const ESCAPED: usize = 10;

/// The names, each different within its first bytes: [`LONG`],
/// [`ESCAPED`], one as long as a call can name, one a byte longer, and two
/// ordinary ones.
fn names() -> Vec<String> {
    let mut n: Vec<String> = (0..LONG)
        .map(|i| format!("a{i:02}{}.java", "p".repeat(300_000)))
        .collect();
    n.extend((0..ESCAPED).map(|i| format!("b{i:02}{}.java", "\u{1}".repeat(3_000))));
    n.push(format!("c0{}", "q".repeat(MAX_PATH_LEN - 2)));
    n.push(format!("c1{}", "q".repeat(MAX_PATH_LEN - 1)));
    n.push("f".into());
    n.push("lines".into());
    n
}

struct Hostile {
    repo: Repo,
    base: String,
    tip: String,
}

/// Two commits that both have every name; the second changes every file.
fn hostile() -> Hostile {
    hostile_with(names())
}

fn hostile_with(names: Vec<String>) -> Hostile {
    let g = Repo::new();
    let commit = |version: &str, parents: &[String], n: usize| {
        let same = g.blob(&format!("class Needle {{ int {version}; }}\n"));
        let pad = "z".repeat(200);
        let many: String = (0..2_000)
            .map(|i| format!("Needle {version} {i} {pad}\n"))
            .collect();
        let many = g.blob(&many);
        let files: Vec<(String, String)> = names
            .iter()
            .map(|f| {
                let b = if f == "lines" { &many } else { &same };
                (f.clone(), b.clone())
            })
            .collect();
        g.commit(&g.tree(&files), parents, PLAIN, "c\n", n)
    };
    let base = commit("one", &[], 1);
    let tip = commit("two", std::slice::from_ref(&base), 2);
    Hostile { repo: g, base, tip }
}

/// The paths of a page's rows, as served.
fn paths(tool: &str, v: &Value) -> Vec<Value> {
    let r = &v["results"];
    let rows = match tool {
        "list_tree" => &r["entries"],
        "where_else" => &r["occurrences"],
        "compare_revisions" | "read_commit" => &r["changes"],
        t if t.starts_with("lf_nav") => &r["results"],
        _ => r,
    };
    rows.as_array().unwrap().clone()
}

fn all_calls(h: &Hostile) -> Vec<(&'static str, Value)> {
    let search = |mode: &str| json!({"query": "Needle", "case_sensitive": true, "mode": mode});
    let mut every_line = search("matches");
    every_line["lines_per_file"] = json!(100_000);
    let compare = json!({"repo": REPO, "base": h.base, "head": h.tip});
    let mut patches = compare.clone();
    patches["patch"] = json!(true);
    let read = json!({"repo": REPO, "commit": h.tip});
    let mut read_patches = read.clone();
    read_patches["patch"] = json!(true);
    vec![
        ("search_code", search("matches")),
        ("search_code", every_line),
        ("search_code", search("files")),
        ("list_tree", json!({"repo": REPO})),
        ("compare_revisions", compare),
        ("compare_revisions", patches),
        ("read_commit", read),
        ("read_commit", read_patches),
        ("lf_nav_references", json!({"symbol": "Needle"})),
    ]
}

/// Whether `v` holds a cut path anywhere in its rows.
fn has_cut_path(rows: &[Value]) -> bool {
    rows.iter().any(|r| r["path_cut"] == true)
}

fn assert_bounded(what: &str, v: &Value) {
    let limit = Budgets::default().response_bytes + ENVELOPE_BYTES;
    let n = bytes(v);
    println!("{what}: {n} bytes");
    assert!(n <= limit, "{what}: {n} bytes, over {limit}");
}

/// The paged tools: bounded pages, every row once, a cut path marked and
/// disclosed.
#[test]
fn every_paged_answer_is_bounded_and_whole() {
    let h = hostile();
    let set = Toolset::default().with_history(true).unwrap();
    let core = h.repo.core_with(&h.tip, set.with_nav(true).unwrap());
    let want: BTreeSet<String> = names()
        .iter()
        .map(|n| n[..n.len().min(MAX_PATH_LEN)].to_owned())
        .collect();
    for (tool, args) in all_calls(&h) {
        let all = cursor_pages(&core, tool, &args);
        let mut got = Vec::new();
        for (i, v) in all.iter().enumerate() {
            assert_bounded(&format!("{tool} {args} page {i}"), v);
            let rows = paths(tool, v);
            let omitted = rows.iter().any(|r| r["lines_omitted"].as_u64() > Some(0));
            if has_cut_path(&rows) {
                assert_eq!(v["complete"], false, "{tool} {args}");
                let cut = rows.iter().filter(|r| r["path_cut"] == true).count();
                let e = budget_entries(v);
                assert!(!e.is_empty(), "{tool} {args}: {}", v["skipped"]);
                assert!(
                    e.iter().map(|e| e["count"].as_u64().unwrap()).sum::<u64>() >= cut as u64,
                    "{tool} {args}: {e:?}"
                );
            }
            if omitted && args["lines_per_file"].is_u64() {
                assert_eq!(v["complete"], false, "{tool} {args}");
            }
            for r in &rows {
                if let Some(lines) = r["lines"].as_array() {
                    let left = r["lines_omitted"].as_u64().unwrap_or(0);
                    assert_eq!(lines.len() as u64 + left, r["match_count"], "{tool} {args}");
                }
                let p = r["path"].as_str().unwrap();
                let cut = r["path_cut"] == true;
                assert!(p.len() <= MAX_PATH_LEN);
                assert_eq!(
                    cut,
                    p.starts_with('a') || p.starts_with("c1"),
                    "{tool}: {}",
                    &p[..4]
                );
                got.push(p.to_owned());
            }
        }
        if tool == "lf_nav_references" {
            // One row a line: `lines` alone has 2,000.
            got.dedup();
            continue;
        }
        let once: BTreeSet<String> = got.iter().cloned().collect();
        assert_eq!(got.len(), once.len(), "{tool} {args}: a row twice");
        assert_eq!(once, want, "{tool} {args}");
    }
}

/// A page that ends on a cut path goes on after the whole one: with every
/// path cut, each page does.
#[test]
fn a_page_that_ends_on_a_cut_path_loses_and_repeats_nothing() {
    let names = (0..150).map(|i| format!("a{i:03}{}.java", "p".repeat(5_000)));
    let h = hostile_with(names.collect());
    let set = Toolset::default().with_history(true).unwrap();
    let core = h.repo.core_with(&h.tip, set.with_nav(true).unwrap());
    let compare = json!({"repo": REPO, "base": h.base, "head": h.tip});
    for (tool, args) in [
        ("compare_revisions", compare),
        ("read_commit", json!({"repo": REPO, "commit": h.tip})),
        ("list_tree", json!({"repo": REPO})),
        ("lf_nav_references", json!({"symbol": "Needle"})),
        ("lf_nav_definitions", json!({"symbol": "Needle"})),
    ] {
        let all = cursor_pages(&core, tool, &args);
        assert!(all.len() > 1, "{tool}: one page");
        let rows = all.iter().flat_map(|v| paths(tool, v));
        let got: Vec<String> = rows
            .map(|r| r["path"].as_str().unwrap()[..4].to_owned())
            .collect();
        let want: Vec<String> = (0..150).map(|i| format!("a{i:03}")).collect();
        assert_eq!(got, want, "{tool}");
    }
}

/// Every line of a page links with the whole path, up to a bound.
#[test]
fn the_links_of_a_page_are_bounded() {
    let g = Repo::new();
    let path = "p".repeat(MAX_PATH_LEN - 1);
    let tree = g.file(&path, &"Needle\n".repeat(6_000));
    let tip = g.commit(&tree, &[], PLAIN, "c\n", 1);
    let (n, text) = page(g.core(&tip), "/search?q=Needle&lpf=all");
    assert!(n > 8 << 20, "{n} bytes: not enough lines for the bound");
    assert!(n <= 10 << 20, "{n} bytes");
    let mut numbers = text.split("<th scope=\"row\">").skip(1);
    assert!(numbers.any(|t| t.starts_with(|c: char| c.is_ascii_digit())));
}

/// Git's limits, met by a repository's own commits.
#[derive(Debug, Default)]
struct Stopped {
    inner: MirrorDiff,
    commit: bool,
    diff: bool,
    blobs: bool,
}

fn limit<T>() -> anyhow::Result<T> {
    Err(lanternfish_core::Error::GitLimit {
        git_dir: None,
        kind: LimitKind::Memory,
    }
    .into())
}

impl RevisionDiff for Stopped {
    fn diff(&self, r: &RepoInfo, base: &str, head: &str) -> anyhow::Result<Arc<TreeDiff>> {
        if self.diff {
            return Ok(Arc::new(TreeDiff {
                entries: Vec::new(),
                truncated: true,
                stopped_early: true,
            }));
        }
        self.inner.diff(r, base, head)
    }
    fn commit_tree(&self, r: &RepoInfo, commit: &str) -> anyhow::Result<String> {
        if self.commit {
            return limit();
        }
        self.inner.commit_tree(r, commit)
    }
    fn blob_sizes(&self, r: &RepoInfo, oids: &[&str]) -> anyhow::Result<Vec<Option<u64>>> {
        self.inner.blob_sizes(r, oids)
    }
    fn read_blobs(&self, r: &RepoInfo, oids: &[&str]) -> anyhow::Result<Vec<Option<Vec<u8>>>> {
        if self.blobs {
            return limit();
        }
        self.inner.read_blobs(r, oids)
    }
}

/// What git was stopped at is said: a patch, a whole comparison, and a
/// commit, which is no server fault.
#[test]
fn a_comparison_git_did_not_finish_says_what_is_missing() {
    let g = Repo::new();
    let base = g.commit(&g.file("f", "one\n"), &[], PLAIN, "c\n", 1);
    let parent = std::slice::from_ref(&base);
    let tip = g.commit(&g.file("f", "two\n"), parent, PLAIN, "c\n", 2);
    let core = |stopped: Stopped| {
        g.core_of(
            &tip,
            CoreConfig {
                diff: Some(Arc::new(stopped)),
                ..Default::default()
            },
        )
    };
    let args = json!({"repo": REPO, "base": base, "head": "main", "patch": true});

    let blobs = Stopped {
        blobs: true,
        ..Default::default()
    };
    let v = answer(&core(blobs), "compare_revisions", &args);
    assert_eq!(v["complete"], false, "{v}");
    assert_eq!(v["results"]["changes"][0]["reason"], "budget", "{v}");
    assert!(!budget_entries(&v).is_empty(), "{v}");

    let diff = Stopped {
        diff: true,
        ..Default::default()
    };
    let v = answer(&core(diff), "compare_revisions", &args);
    assert_eq!(v["complete"], false, "{v}");
    let hint = budget_entries(&v)[0].to_string();
    assert!(hint.contains("none of its changed paths"), "{hint}");

    let commit = Stopped {
        commit: true,
        ..Default::default()
    };
    let e = tools::call(
        &core(commit),
        &Principal::user("bob"),
        "compare_revisions",
        &args,
        CancelToken::new(),
    )
    .map(|o| o.structured)
    .unwrap_err()
    .to_json()
    .to_string();
    assert!(e.contains("too large to read"), "{e}");
}

/// The tools without pages.
#[test]
fn every_other_answer_is_bounded() {
    let h = hostile();
    let set = Toolset::default().with_history(true).unwrap();
    let core = h.repo.core_with(&h.tip, set.with_nav(true).unwrap());
    let file = json!({"repo": REPO, "path": "f"});
    let calls = [
        ("glob", json!({"pattern": "**", "k": 1000})),
        ("glob", json!({"pattern": "a*", "k": 5})),
        ("where_else", json!({"target": {"file": file}})),
        ("list_refs", json!({"repo": REPO})),
        ("list_repos", json!({})),
        ("read_file", json!({"repo": REPO, "path": "lines"})),
        ("explain_query", json!({"query": "Needle"})),
        ("file_history", file.clone()),
        ("blame", file.clone()),
        ("list_commits", json!({"repo": REPO})),
        ("lf_nav_definitions", json!({"symbol": "Needle"})),
    ];
    for (tool, args) in calls {
        let v = answer(&core, tool, &args);
        assert_bounded(&format!("{tool} {args}"), &v);
        if matches!(tool, "glob" | "where_else") {
            let rows = paths(tool, &v);
            assert!(has_cut_path(&rows), "{tool}: a long path is shown, cut");
            assert_eq!(v["complete"], false, "{tool}");
            assert!(!budget_entries(&v).is_empty(), "{tool}");
        }
    }
}

/// The tools that cite a place as one string.
#[test]
fn cited_places_are_bounded() {
    let h = hostile();
    let m = h.repo.manifest(&h.tip);
    let owned = lanternfish_deps::default_parsers();
    let parsers: Vec<&dyn EcosystemParser> = owned.iter().map(|p| p.as_ref()).collect();
    let mut corpus = lanternfish_deps::extract_corpus_with(
        &m,
        &[],
        &parsers,
        &lanternfish_deps::Limits::DEFAULT,
        None,
        |_| {},
    )
    .unwrap();
    let resolved = lanternfish_deps::resolve::resolve(&mut corpus);
    let db = h.repo.dir.path().join("deps.db");
    lanternfish_deps::store::write_with(&db, &corpus, &resolved, &[], None).unwrap();
    let deps = DepsDb::open(&db).unwrap();
    let core = h
        .repo
        .core_with(&h.tip, Toolset::new(Arm::Full, Some(deps)).unwrap());
    for (tool, args) in [
        (
            "search_sets",
            json!({"terms": {"A": {"query": "Needle"}, "B": {"path": "a*"}}, "expr": "A AND B"}),
        ),
        (
            "verify_claims",
            json!({"claims": [{
                "repo": REPO,
                "kind": "contains",
                "subject": {"query": "Needle"},
                "cite": format!("{REPO}@main:f#L1"),
            }]}),
        ),
    ] {
        let v = answer(&core, tool, &args);
        let n = bytes(&v);
        assert!(n <= ENVELOPE_BYTES, "{tool}: {n} bytes");
        assert!(v.to_string().contains('…'), "{tool}: {v}");
    }
}

fn page(core: Core, url: &str) -> (usize, String) {
    let srv = web::serve(core, web::tokens(), None, |_| {});
    let cookie = srv.sign_in(web::ALICE);
    let r = srv.get(url, Some(&cookie), &[]);
    let text = r.text().to_string();
    assert_eq!(r.status, 200, "{}", &text[..text.len().min(2000)]);
    (text.len(), text)
}

/// The pages over the same answers: bounded, a cut path marked and never
/// linked, an answer that left something out shown as incomplete.
#[test]
fn pages_mark_a_cut_path_and_never_link_it() {
    let h = hostile();
    let set = || {
        Toolset::default()
            .with_history(true)
            .unwrap()
            .with_nav(true)
            .unwrap()
    };
    let (repo, base, tip) = ("fixtures%2Fsizes", &h.base, &h.tip);
    for url in [
        "/search?q=Needle&lpf=all".to_owned(),
        "/search?q=Needle&mode=files".to_owned(),
        format!("/tree?repo={repo}"),
        "/find?q=**".to_owned(),
        format!("/compare?repo={repo}&base={base}&head={tip}"),
        format!("/commit?repo={repo}&commit={tip}"),
    ] {
        let (n, text) = page(h.repo.core_with(&h.tip, set()), &url);
        println!("{url}: {n} bytes");
        assert!(n <= 12 << 20, "{url}: {n} bytes");
        assert!(text.contains("(path cut)"), "{url}: the cut is marked");
        assert!(text.contains("Incomplete"), "{url}: and disclosed");
        let linked = web::urls(&text)
            .iter()
            .any(|u| u.contains("path=a00") || u.contains("path=c1"));
        assert!(!linked, "{url}: links a cut path");
    }
}
