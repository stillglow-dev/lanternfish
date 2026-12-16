//! D42 content globs on the wire, and their leak batteries
//! (docs/design/content-rules.md §6.1, §7, §8).
//!
//! The corpus has one blob at two paths where one path is excluded by a
//! `never_index_content` glob, and one blob that is content-indexed only
//! because of a hidden repo's `always_index_content` placement (the visible
//! occurrences are over the cap), and the reverse (allowed in the hidden
//! repo, excluded in a visible one).
//!
//! - **Oracle equality.** For each principal (sees both public repos, one,
//!   the other, or neither), every response on the full index under
//!   `RefSetVisibility` equals the response on an index of only that
//!   principal's visible refs under `AllVisible` (same rules), structured
//!   and text, snapshot tokens normalized. So a hidden occurrence changes
//!   no visible result, count, `skipped[]` entry, reason or `complete`.
//! - **Pages and spans.** The `list_tree` and `search_code` calls of the
//!   battery again on the `default` arm under a 1 KiB response cap (every
//!   answer of this corpus fits it) and a 256-byte one (which pages), every
//!   search with `spans: true`, every cursor followed to its last page on
//!   both sides (lane `list-tree-cursor`), with the same equality.
//! - **Wire.** An excluded file is listed with `excluded_by_config`, never
//!   answers a content hit, and blocks a `contains` negative; an over-cap
//!   occurrence of a blob indexed elsewhere stays `file_too_large`.

#[path = "support/corpus.rs"]
mod corpus;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use lanternfish_core::{Engine, Manifest, SkipRules};
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::deps::DepsDb;
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::{AllVisible, RefSetVisibility, Visibility};
use serde_json::{Value, json};

const MIB: usize = 1 << 20;

fn sized(marker: &str, size: usize) -> String {
    let mut s = format!("{marker}\n");
    while s.len() < size {
        s.push_str("filler line of the content-rules leak corpus\n");
    }
    s.truncate(size);
    s
}

fn rules() -> SkipRules {
    SkipRules::LEGACY_D2
        .with_globs(vec!["big/**".into()], vec!["vendor/**".into()])
        .unwrap()
}

/// `p/one` and `p/two` are public; `h/secret` is hidden from everyone but
/// `all`.
fn corpus(root: &Path) -> Manifest {
    let dup = "fn dup_marker_function() {}\n".to_string();
    let mid = sized("MIDBLOB_MARKER", MIB + MIB / 2);
    let shared = "SHARED_SECRETLESS_MARKER line\n".to_string();
    corpus::make_corpus(
        root,
        "rules",
        vec![
            (
                "p/one",
                "main",
                vec![
                    (
                        "main",
                        vec![
                            ("src/dup.js", dup.clone()),
                            ("src/mid.txt", mid.clone()),
                            ("src/a.txt", "ONE_A_MARKER\n".into()),
                        ],
                    ),
                    (
                        "next",
                        vec![
                            ("src/dup.js", dup.clone()),
                            ("src/mid.txt", mid.clone()),
                            ("src/a.txt", "ONE_A_MARKER changed\n".into()),
                        ],
                    ),
                ],
            ),
            (
                "p/two",
                "main",
                vec![
                    (
                        "main",
                        vec![
                            ("vendor/dup.js", dup.clone()),
                            ("vendor/shared.txt", shared.clone()),
                            ("README.md", "TWO_README_MARKER\n".into()),
                        ],
                    ),
                    // The excluded blob moves to an allowed path, and an
                    // excluded file changes.
                    (
                        "next",
                        vec![
                            ("src/n.js", dup),
                            ("vendor/shared.txt", format!("{shared}more\n")),
                            ("README.md", "TWO_README_MARKER\n".into()),
                        ],
                    ),
                ],
            ),
            (
                "h/secret",
                "main",
                vec![(
                    "main",
                    vec![
                        ("big/mid.txt", mid),
                        ("src/shared.txt", shared),
                        ("src/s.txt", "SECRET_ONLY_MARKER\n".into()),
                    ],
                )],
            ),
        ],
    )
}

fn sees(who: &str, repo: &str) -> bool {
    match who {
        "all" => true,
        "both" => repo.starts_with("p/"),
        "one" => repo == "p/one",
        "two" => repo == "p/two",
        _ => false,
    }
}

const WHO: [&str; 4] = ["both", "one", "two", "none"];

fn restrict(m: &Manifest, who: &str) -> Manifest {
    let mut r = m.clone();
    r.repos.retain(|repo| sees(who, &repo.repo_id));
    r
}

/// An index under [`rules`] and a dependency graph (for the full toolset,
/// `verify_claims` included).
struct Side {
    snap: Arc<dyn IndexSnapshot>,
    graph: PathBuf,
}

fn build(m: &Manifest, dir: &Path) -> Side {
    std::fs::create_dir_all(dir).unwrap();
    let mut e = SpikeEngine::legacy_d2().with_rules(rules());
    e.index(m, dir).unwrap();
    Side {
        snap: Arc::new(SpikeSnapshot::open(m, dir, 1).unwrap()),
        graph: corpus::build_graph(m, &dir.join("graph.db")),
    }
}

fn clock() -> Arc<ManualClock> {
    Arc::new(ManualClock::fixed())
}

fn core(side: &Side, vis: Arc<dyn Visibility>) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(side.snap.clone())),
        vis,
        clock(),
        CoreConfig {
            toolset: Toolset::new(Arm::Full, Some(DepsDb::open(&side.graph).unwrap())).unwrap(),
            ..Default::default()
        },
    )
}

/// The `default` arm (which pages `list_tree` and `search_code` and marks
/// spans) under a response cap of `cap` bytes.
fn paging_core(side: &Side, vis: Arc<dyn Visibility>, cap: usize) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(side.snap.clone())),
        vis,
        clock(),
        CoreConfig {
            toolset: Toolset::new(Arm::Default, None).unwrap(),
            budgets: Budgets {
                response_bytes: cap,
                ..Budgets::default()
            },
            ..Default::default()
        },
    )
}

/// The cursor of an answer: `list_tree`'s `results.cursor`, or
/// `search_code`'s envelope `cursor`.
fn cursor_of(v: &Value) -> Option<String> {
    v["ok"]["results"]["cursor"]
        .as_str()
        .or(v["ok"]["cursor"].as_str())
        .map(String::from)
}

/// Cursor tokens (`lfc1.` and 22 characters) replaced by their first
/// appearance index, in the structured answer and the text alike.
fn normalize_cursors(seq: &mut [Value]) {
    let mut seen: Vec<String> = Vec::new();
    let mut name = |t: &str| {
        let i = seen.iter().position(|x| x == t).unwrap_or_else(|| {
            seen.push(t.to_string());
            seen.len() - 1
        });
        format!("C{i}")
    };
    for v in seq {
        let text = v["text"].as_str().unwrap_or_default().to_string();
        let mut out = String::new();
        let mut rest = text.as_str();
        while let Some(at) = rest.find("lfc1.") {
            out.push_str(&rest[..at]);
            let tok = &rest[at..(at + 27).min(rest.len())];
            out.push_str(&name(tok));
            rest = &rest[at + tok.len()..];
        }
        out.push_str(rest);
        if v.get("text").is_some() {
            v["text"] = json!(out);
        }
        for at in ["/ok/cursor", "/ok/results/cursor"] {
            if let Some(c) = v.pointer_mut(at)
                && let Some(t) = c.as_str().map(String::from)
            {
                *c = json!(name(&t));
            }
        }
    }
}

fn call(core: &Core, who: &str, tool: &str, args: &Value) -> Value {
    if tool == "api_search" {
        let body = serde_json::to_vec(args).unwrap();
        let r = lanternfish_server::zoekt_api::api_search(
            core,
            &Principal::user(who),
            &body,
            CancelToken::new(),
        );
        let v: Value = serde_json::from_slice(&r.body).unwrap();
        return json!({"api": {"status": r.status, "body": v}});
    }
    match tools::call(core, &Principal::user(who), tool, args, CancelToken::new()) {
        Ok(o) => json!({"ok": o.structured, "text": o.text}),
        Err(e) => json!({"err": e.to_json(), "text": tools::error_text(&e)}),
    }
}

fn normalize(seq: &mut [Value]) {
    let mut seen: Vec<String> = Vec::new();
    for v in seq {
        let Some(t) = v["ok"]
            .get("snapshot")
            .and_then(Value::as_str)
            .map(String::from)
        else {
            continue;
        };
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

const MARKERS: [&str; 7] = [
    "dup_marker_function",
    "MIDBLOB_MARKER",
    "SHARED_SECRETLESS_MARKER",
    "ONE_A_MARKER",
    "TWO_README_MARKER",
    "SECRET_ONLY_MARKER",
    "filler line",
];

/// Every tool that reports content, paths or reasons, over every repo
/// (visible, hidden, nonexistent) and every path of the corpus.
fn battery() -> Vec<(&'static str, Value)> {
    let repos = ["p/one", "p/two", "h/secret", "p/none"];
    let paths = [
        "src/dup.js",
        "vendor/dup.js",
        "src/mid.txt",
        "big/mid.txt",
        "vendor/shared.txt",
        "src/shared.txt",
        "src/a.txt",
        "src/s.txt",
        "README.md",
    ];
    let mut out = Vec::new();
    for m in MARKERS {
        out.push(("search_code", json!({"query": m})));
        out.push((
            "search_code",
            json!({"query": m, "response_format": "detailed"}),
        ));
        for r in repos {
            out.push(("search_code", json!({"query": m, "scope": {"repos": [r]}})));
            out.push((
                "search_code",
                json!({"query": m, "scope": {"repos": [r], "path": "**"}}),
            ));
            out.push((
                "verify_claims",
                json!({"claims": [{"repo": r, "kind": "contains", "subject": {"query": m}}]}),
            ));
        }
    }
    out.push(("search_code", json!({"query": "zzz_absent_zzz"})));
    for r in repos {
        out.push(("list_tree", json!({"repo": r, "depth": 3})));
        out.push(("glob", json!({"pattern": "**", "repos": [r], "k": 1000})));
        for p in paths {
            out.push(("read_file", json!({"repo": r, "path": p})));
            out.push((
                "search_code",
                json!({"query": "x", "scope": {"repos": [r], "path": p}}),
            ));
        }
    }
    out.push(("glob", json!({"pattern": "**", "k": 1000})));
    for r in repos {
        for p in paths {
            for mode in [None, Some("near")] {
                let mut a = json!({"target": {"file": {"repo": r, "path": p}}});
                if let Some(m) = mode {
                    a["mode"] = json!(m);
                }
                out.push(("where_else", a));
            }
        }
        for (base, head) in [("main", "next"), ("next", "main")] {
            for patch in [false, true] {
                out.push((
                    "compare_revisions",
                    json!({"repo": r, "base": base, "head": head, "patch": patch}),
                ));
            }
        }
    }
    for m in MARKERS {
        out.push(("where_else", json!({"target": {"snippet": m}})));
        out.push(("api_search", json!({"Q": m, "Opts": {}})));
        out.push((
            "api_search",
            json!({"Q": m, "Opts": {"Lanternfish": {"Partial": "disclose"}}}),
        ));
    }
    out
}

/// Blob targets for `where_else`: every blob of every repo's branches.
fn blob_targets(m: &Manifest) -> Vec<(&'static str, Value)> {
    let mut ids = std::collections::BTreeSet::new();
    for r in &m.repos {
        for rf in &r.refs {
            let out = corpus::git(&r.mirror_path, &["ls-tree", "-r", &rf.commit]);
            for l in out.lines() {
                let oid = l.split_whitespace().nth(2).unwrap();
                ids.insert(oid.to_string());
            }
        }
    }
    ids.into_iter()
        .map(|b| ("where_else", json!({"target": {"blob": b}})))
        .collect()
}

/// The hidden occurrence never changes what a visible principal gets: on
/// the full index each principal's responses equal those on an index of
/// only what they see (byte equality, tokens normalized).
#[test]
fn hidden_occurrences_change_no_visible_response() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let m = corpus(&dir.path().join("corpus"));
    let full = build(&m, &dir.path().join("full"));
    let vis = RefSetVisibility::from_rules(
        [
            ("all", &["*"][..]),
            ("both", &["p/*"][..]),
            ("one", &["p/one"][..]),
            ("two", &["p/two"][..]),
            ("none", &["p/none"][..]),
        ],
        clock().now(),
    )
    .unwrap();
    let on_full = core(&full, Arc::new(vis));
    let mut calls = battery();
    calls.extend(blob_targets(&m));
    for who in WHO {
        let r = restrict(&m, who);
        let mut a: Vec<Value> = Vec::new();
        let mut b: Vec<Value> = Vec::new();
        // An empty restricted corpus has no index to build: its answers
        // are compared to the empty-visibility answers on the full index
        // under a principal who sees nothing there either.
        let on_restricted = if r.repos.is_empty() {
            let vis = RefSetVisibility::from_rules([("x", &["p/none"][..])], clock().now());
            Some((core(&full, Arc::new(vis.unwrap())), "x"))
        } else {
            let side = build(&r, &dir.path().join(format!("only-{who}")));
            Some((core(&side, Arc::new(AllVisible::new(clock().now()))), who))
        };
        let (rc, rwho) = on_restricted.unwrap();
        for (tool, args) in &calls {
            // Warm every cache as `all` first.
            let _ = call(&on_full, "all", tool, args);
            a.push(call(&on_full, who, tool, args));
            b.push(call(&rc, rwho, tool, args));
        }
        normalize(&mut a);
        normalize(&mut b);
        // The battery is not error against error: every tool answers.
        if who == "both" {
            for tool in [
                "search_code",
                "verify_claims",
                "list_tree",
                "glob",
                "read_file",
                "where_else",
                "compare_revisions",
            ] {
                assert!(
                    calls
                        .iter()
                        .zip(&a)
                        .any(|((t, _), v)| *t == tool && v.get("ok").is_some()),
                    "{tool}: no call answered"
                );
            }
            assert!(
                a.iter().any(|v| v["api"]["status"] == 200
                    && v["api"]["body"]["Result"]["FileCount"].as_u64() > Some(0)),
                "api_search: no call answered with rows: {}",
                a.iter().find(|v| v.get("api").is_some()).unwrap()
            );
        }
        for (i, ((tool, args), (x, y))) in calls.iter().zip(a.iter().zip(&b)).enumerate() {
            assert_eq!(x, y, "{who} call {i} {tool} {args}");
        }
        // Nothing from the hidden repo appears.
        let all = serde_json::to_string(&a).unwrap();
        for taint in ["SECRET_ONLY_MARKER\\n", "h/secret@", "big/mid.txt\""] {
            assert!(
                !all.contains(taint) || calls.iter().any(|(_, x)| x.to_string().contains(taint)),
                "{who}: {taint}"
            );
        }
    }
}

fn ok(v: &Value) -> &Value {
    v.get("ok").unwrap_or_else(|| panic!("{v}"))
}

fn result_paths(v: &Value) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = ok(v)["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["repo"].as_str().unwrap().to_string(),
                r["path"].as_str().unwrap_or("").to_string(),
            )
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

fn skipped(v: &Value) -> BTreeMap<(String, String), u64> {
    let mut out = BTreeMap::new();
    for s in ok(v)["skipped"].as_array().unwrap() {
        let reason = s["reason"].as_str().unwrap();
        if lanternfish_server::meta::is_path_only(reason) {
            *out.entry((
                reason.to_string(),
                s["scope"]["repo"].as_str().unwrap().to_string(),
            ))
            .or_default() += s["count"].as_u64().unwrap();
        }
    }
    out
}

/// What the wire says for excluded and over-cap occurrences.
#[test]
fn excluded_files_are_disclosed_and_never_answer_content() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let m = corpus(&dir.path().join("corpus"));
    let full = build(&m, &dir.path().join("full"));
    let c = core(&full, Arc::new(AllVisible::new(clock().now())));

    // One blob at src/dup.js and vendor/dup.js: only the allowed
    // occurrence answers.
    let v = call(
        &c,
        "all",
        "search_code",
        &json!({"query": "dup_marker_function"}),
    );
    assert_eq!(
        result_paths(&v),
        [("p/one".to_string(), "src/dup.js".to_string())],
        "{v}"
    );
    // The 1.5 MiB blob is indexed for h/secret's big/mid.txt only.
    let v = call(
        &c,
        "all",
        "search_code",
        &json!({"query": "MIDBLOB_MARKER"}),
    );
    assert_eq!(
        result_paths(&v),
        [("h/secret".to_string(), "big/mid.txt".to_string())],
        "{v}"
    );
    // Listings name the reason; the wire never names the pattern.
    let v = call(
        &c,
        "all",
        "list_tree",
        &json!({"repo": "p/two", "depth": 3}),
    );
    let entries = ok(&v)["results"]["entries"].as_array().unwrap();
    let reason = |p: &str| {
        entries
            .iter()
            .find(|e| e["path"] == p)
            .unwrap_or_else(|| panic!("{p}: {v}"))["reason"]
            .clone()
    };
    assert_eq!(reason("vendor/dup.js"), json!("excluded_by_config"));
    assert_eq!(reason("vendor/shared.txt"), json!("excluded_by_config"));
    assert!(!v.to_string().contains("vendor/**"), "{v}");
    let v = call(
        &c,
        "all",
        "list_tree",
        &json!({"repo": "p/one", "depth": 3}),
    );
    let mid = ok(&v)["results"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"] == "src/mid.txt")
        .unwrap()
        .clone();
    assert_eq!(mid["reason"], json!("file_too_large"), "{v}");
    // A scoped search over an excluded file: no hit, complete, one skip
    // with its reason.
    let v = call(
        &c,
        "all",
        "search_code",
        &json!({"query": "dup_marker_function", "scope": {"repos": ["p/two"], "path": "**"}}),
    );
    assert_eq!(result_paths(&v), []);
    assert_eq!(ok(&v)["complete"], json!(true), "{v}");
    assert_eq!(
        skipped(&v),
        [(("excluded_by_config".to_string(), "p/two".to_string()), 2)].into(),
        "{v}"
    );
    // An excluded file blocks a `contains` negative: its text was never
    // indexed, so an absence cannot be asserted over it.
    let v = call(
        &c,
        "all",
        "verify_claims",
        &json!({"claims": [{"repo": "p/two", "kind": "contains",
                            "subject": {"query": "NoSuchThingAnywhere"}}]}),
    );
    let r = &ok(&v)["results"][0];
    assert_eq!(r["verdict"], json!("unverifiable"), "{v}");
    assert_eq!(r["reason_code"], json!("path_only_in_scope"), "{v}");
    // Scoped away from the excluded files, the negative is complete.
    let v = call(
        &c,
        "all",
        "verify_claims",
        &json!({"claims": [{"repo": "p/two", "kind": "contains",
                            "subject": {"query": "NoSuchThingAnywhere",
                                        "scope": {"path": "README.md"}}}]}),
    );
    assert_eq!(
        ok(&v)["results"][0]["verdict"],
        json!("contradicted"),
        "{v}"
    );
    // `read_file` on an excluded file is `not_text` with its reason.
    let v = call(
        &c,
        "all",
        "read_file",
        &json!({"repo": "p/two", "path": "vendor/dup.js"}),
    );
    assert!(v.to_string().contains("excluded_by_config"), "{v}");
}

/// Response caps of the paged battery: 1 KiB, under which every answer of
/// this small corpus fits whole (so it checks spans, not pages), and one
/// that pages its listings and searches.
const CAPS: [usize; 2] = [1 << 10, 256];

/// The battery's `list_tree` and `search_code` calls on the `default` arm
/// under each of [`CAPS`], every search with `spans: true`, every cursor
/// followed to its last page on both sides: a hidden occurrence changes no
/// page, cursor position, `before`, span or cut.
#[test]
fn hidden_occurrences_change_no_page_or_span() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let m = corpus(&dir.path().join("corpus"));
    let full = build(&m, &dir.path().join("full"));
    let vis = RefSetVisibility::from_rules(
        [
            ("all", &["*"][..]),
            ("both", &["p/*"][..]),
            ("one", &["p/one"][..]),
            ("two", &["p/two"][..]),
            ("none", &["p/none"][..]),
        ],
        clock().now(),
    )
    .unwrap();
    let vis = Arc::new(vis);
    let calls: Vec<(&str, Value)> = battery()
        .into_iter()
        .filter(|(t, _)| matches!(*t, "list_tree" | "search_code"))
        .map(|(t, mut a)| {
            if t == "search_code" {
                a["spans"] = json!(true);
            }
            (t, a)
        })
        .collect();
    for cap in CAPS {
        let on_full = paging_core(&full, vis.clone(), cap);
        let (mut pages, mut spanned) = (0usize, 0usize);
        for who in WHO {
            let r = restrict(&m, who);
            let (rc, rwho) = if r.repos.is_empty() {
                let vis = RefSetVisibility::from_rules([("x", &["p/none"][..])], clock().now());
                (paging_core(&full, Arc::new(vis.unwrap()), cap), "x")
            } else {
                let side = build(&r, &dir.path().join(format!("paged-{cap}-{who}")));
                (
                    paging_core(&side, Arc::new(AllVisible::new(clock().now())), cap),
                    who,
                )
            };
            let mut a: Vec<Value> = Vec::new();
            let mut b: Vec<Value> = Vec::new();
            let mut asked: Vec<Value> = Vec::new();
            for (tool, args) in &calls {
                let _ = call(&on_full, "all", tool, args);
                a.push(call(&on_full, who, tool, args));
                b.push(call(&rc, rwho, tool, args));
                asked.push(args.clone());
                let mut n = 0;
                while let (Some(ca), Some(cb)) =
                    (cursor_of(a.last().unwrap()), cursor_of(b.last().unwrap()))
                {
                    n += 1;
                    assert!(n <= 40, "{who} {tool} {args}: too many pages");
                    let mut x = args.clone();
                    x["cursor"] = json!(ca);
                    let _ = call(&on_full, "all", tool, &x);
                    a.push(call(&on_full, who, tool, &x));
                    asked.push(x);
                    let mut y = args.clone();
                    y["cursor"] = json!(cb);
                    b.push(call(&rc, rwho, tool, &y));
                }
                pages += n;
            }
            spanned += a
                .iter()
                .filter(|v| {
                    v["ok"]["results"]
                        .as_array()
                        .is_some_and(|r| r.iter().any(|x| x.get("spans").is_some()))
                })
                .count();
            normalize(&mut a);
            normalize(&mut b);
            normalize_cursors(&mut a);
            normalize_cursors(&mut b);
            for (i, (args, (x, y))) in asked.iter().zip(a.iter().zip(&b)).enumerate() {
                assert_eq!(x, y, "{who} call {i} {args}");
            }
            let all = serde_json::to_string(&a).unwrap();
            for taint in ["SECRET_ONLY_MARKER\\n", "h/secret@", "big/mid.txt\""] {
                assert!(
                    !all.contains(taint)
                        || calls.iter().any(|(_, x)| x.to_string().contains(taint)),
                    "{who}: {taint}"
                );
            }
        }
        // The searches mark lines under every cap; the small cap pages.
        eprintln!("cap {cap}: {pages} pages, {spanned} answers with spans");
        assert!(spanned > 0, "cap {cap}: no answer carried spans");
        assert!(cap > 256 || pages > 0, "cap {cap}: no cursor was followed");
    }
}
