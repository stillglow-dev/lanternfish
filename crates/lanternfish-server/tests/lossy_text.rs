//! Shown text that is not the file's own bytes says so. Search compares
//! bytes, but an answer is text: a byte that is not valid UTF-8 is shown
//! as U+FFFD, so a line copied from such an answer finds nothing.
//!
//! - Every tool that shows file text marks the row or the file with
//!   `text_lossy: true`, and its concise text says it in words.
//! - The mark means the text *shown*: absent when the bad byte lies past
//!   the line cut, and for a file that really holds the character U+FFFD.
//! - A query that holds U+FFFD is answered as written (`complete: true`),
//!   with `query_note`.
//! - Two callers who differ only in what is hidden get the same answers.

#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/web.rs"]
mod web;

use std::sync::{Arc, OnceLock};

use corpus::make_corpus_bytes;
use lanternfish_core::{Engine, Manifest};
use lanternfish_index::SpikeEngine;
use lanternfish_index::nav::NavBuild;
use lanternfish_server::admission::CancelToken;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::RefSetVisibility;
use lanternfish_server::{tools, zoekt_api};
use serde_json::{Value, json};
use web::{ALICE, enc, serve, tokens};

const REPO: &str = "h/enc";
/// What every concise text and page says about an altered text.
const WORDS: &str = "not valid UTF-8";

const LATIN: &[u8] = b"package p\n\n// caf\xe9 LATINMARK\nfunc Latin() {} // \xe9\n";
/// Holds the character U+FFFD itself.
const REAL: &str = "real \u{FFFD} REALMARK\n";

fn files(new: bool) -> Vec<(&'static str, Vec<u8>)> {
    let mut long = b"CUTMARK ".to_vec();
    long.extend(std::iter::repeat_n(b'x', 2000));
    long.extend_from_slice(b"\xe9\n");
    let mut v = vec![
        ("ctx.txt", b"caf\xe9\nCTXMARK\nplain\n".to_vec()),
        ("cut.txt", long),
        ("plain.txt", b"plain PLAINMARK\n".to_vec()),
        ("README.md", b"r\xe9sum\xe9\n".to_vec()),
    ];
    if new {
        v.push(("latin.go", LATIN.to_vec()));
        v.push(("real.txt", REAL.as_bytes().to_vec()));
    }
    v
}

struct Fx {
    _dir: tempfile::TempDir,
    m: Manifest,
    snap: Arc<dyn IndexSnapshot>,
}

fn fx() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| {
        let dir = web::dirs::static_tempdir();
        let m = make_corpus_bytes(
            &dir.path().join("mirrors"),
            "enc",
            vec![
                (
                    REPO,
                    "main",
                    vec![("main", files(true)), ("old", files(false))],
                ),
                (
                    "h/hidden",
                    "main",
                    vec![(
                        "main",
                        vec![("h.txt", b"HIDDENMARK \xe9 LATINMARK\n".to_vec())],
                    )],
                ),
            ],
        );
        let idx = dir.path().join("idx");
        std::fs::create_dir_all(&idx).unwrap();
        SpikeEngine::legacy_d2()
            .with_nav(NavBuild::in_process())
            .index(&m, &idx)
            .unwrap();
        let snap = SpikeSnapshot::open(&m, &idx, 1)
            .unwrap()
            .with_nav(NavBuild::in_process().scheme())
            .unwrap();
        Fx {
            _dir: dir,
            m,
            snap: Arc::new(snap),
        }
    })
}

fn core_on(toolset: Toolset) -> Core {
    let now = ManualClock::fixed().now();
    let vis = RefSetVisibility::from_rules([("alice", &["h/enc"][..])], now).unwrap();
    Core::with_config(
        Arc::new(StaticSource::new(fx().snap.clone())),
        Arc::new(vis),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset,
            ..Default::default()
        },
    )
}

fn core() -> Core {
    core_on(
        Toolset::default()
            .with_nav(true)
            .unwrap()
            .with_history(true)
            .unwrap(),
    )
}

/// The envelope and the concise text of a successful call.
fn call(core: &Core, tool: &str, args: Value) -> (Value, String) {
    let o = tools::call(
        core,
        &Principal::user("alice"),
        tool,
        &args,
        CancelToken::new(),
    )
    .unwrap_or_else(|e| panic!("{tool} {args}: {}", tools::error_text(&e)));
    (o.structured, o.text)
}

#[track_caller]
fn flagged(at: &Value, text: &str) {
    assert_eq!(at["text_lossy"], json!(true), "{at}");
    assert_eq!(text.matches(WORDS).count(), 1, "{text}");
}

#[track_caller]
fn plain(v: &Value, text: &str) {
    assert!(!v.to_string().contains("text_lossy"), "{v}");
    assert!(!text.contains(WORDS), "{text}");
}

#[test]
fn a_search_row_says_its_text_was_altered() {
    let c = core();
    let (v, t) = call(&c, "search_code", json!({"query": "LATINMARK"}));
    assert_eq!(v["results"].as_array().unwrap().len(), 1, "{v}");
    let row = &v["results"][0];
    assert_eq!(row["lines"][0][1], json!("// caf\u{FFFD} LATINMARK"));
    flagged(row, &t);
    // Ranked order builds its rows on another path.
    let (v, t) = call(
        &c,
        "search_code",
        json!({"query": "LATINMARK", "order": "rank"}),
    );
    flagged(&v["results"][0], &t);
    // The copied line finds nothing, and the answer says why that may be.
    let (v, t) = call(
        &c,
        "search_code",
        json!({"query": "// caf\u{FFFD} LATINMARK", "syntax": "pattern"}),
    );
    assert_eq!(v["results"], json!([]));
    assert_eq!(v["complete"], json!(true));
    assert!(
        v["query_note"]
            .as_str()
            .is_some_and(|n| n.contains("U+FFFD")),
        "{v}"
    );
    assert!(t.contains("note: the query holds U+FFFD"), "{t}");
}

#[test]
fn an_altered_context_line_marks_the_row() {
    let c = core();
    let (v, t) = call(&c, "search_code", json!({"query": "CTXMARK"}));
    plain(&v, &t);
    let (v, t) = call(&c, "search_code", json!({"query": "CTXMARK", "context": 1}));
    flagged(&v["results"][0], &t);
}

#[test]
fn only_a_replaced_byte_that_is_shown_is_marked() {
    let c = core();
    for q in ["PLAINMARK", "REALMARK", "CUTMARK"] {
        let (v, t) = call(&c, "search_code", json!({"query": q}));
        assert_eq!(v["results"].as_array().unwrap().len(), 1, "{q}: {v}");
        plain(&v, &t);
        assert!(v.get("query_note").is_none(), "{v}");
    }
    for p in ["plain.txt", "real.txt", "cut.txt"] {
        let (v, t) = call(&c, "read_file", json!({"repo": REPO, "path": p}));
        plain(&v, &t);
    }
    // A search for the character itself finds the file that holds it.
    let (v, _) = call(
        &c,
        "search_code",
        json!({"query": "\u{FFFD} REALMARK", "syntax": "pattern"}),
    );
    assert_eq!(v["results"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!(v["complete"], json!(true));
    assert!(v["query_note"].is_string(), "{v}");
}

#[test]
fn a_read_file_window_says_its_text_was_altered() {
    let c = core();
    let (v, t) = call(&c, "read_file", json!({"repo": REPO, "path": "latin.go"}));
    flagged(&v["results"], &t);
    // The window shown, not the file.
    let (v, t) = call(
        &c,
        "read_file",
        json!({"repo": REPO, "path": "latin.go", "limit": 2}),
    );
    plain(&v, &t);
}

#[test]
fn a_patch_says_its_text_was_altered() {
    let c = core();
    let (v, t) = call(
        &c,
        "compare_revisions",
        json!({"repo": REPO, "base": "old", "head": "main", "patch": true}),
    );
    let rows = v["results"]["changes"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{v}");
    assert_eq!(rows[0]["path"], json!("latin.go"));
    flagged(&rows[0], &t);
    assert!(rows[1].get("text_lossy").is_none(), "{v}");
    let (v, t) = call(
        &c,
        "compare_revisions",
        json!({"repo": REPO, "base": "old", "head": "main"}),
    );
    plain(&v, &t);
}

fn main_commit() -> String {
    let r = fx().m.repos.iter().find(|r| r.repo_id == REPO).unwrap();
    let rf = r.refs.iter().find(|r| r.name == "refs/heads/main").unwrap();
    rf.commit.clone()
}

#[test]
fn history_tools_say_their_text_was_altered() {
    let c = core();
    let (v, t) = call(
        &c,
        "read_commit",
        json!({"repo": REPO, "commit": main_commit(), "patch": true}),
    );
    let lossy: Vec<&str> = v["results"]["changes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["text_lossy"] == json!(true))
        .map(|r| r["path"].as_str().unwrap())
        .collect();
    assert_eq!(lossy, ["README.md", "ctx.txt", "latin.go"], "{v}");
    assert_eq!(t.matches(WORDS).count(), 3, "{t}");
    let (v, t) = call(&c, "blame", json!({"repo": REPO, "path": "latin.go"}));
    let lossy: Vec<u64> = v["results"]["lines"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["text_lossy"] == json!(true))
        .map(|r| r["line"].as_u64().unwrap())
        .collect();
    assert_eq!(lossy, [3, 4], "{v}");
    assert_eq!(t.matches(WORDS).count(), 1, "{t}");
    let (v, t) = call(&c, "blame", json!({"repo": REPO, "path": "real.txt"}));
    plain(&v, &t);
}

#[test]
fn a_nav_row_says_its_text_was_altered() {
    let c = core();
    let (v, t) = call(&c, "lf_nav_definitions", json!({"symbol": "Latin"}));
    flagged(&v["results"]["results"][0], &t);
}

#[test]
fn a_set_evidence_line_says_its_text_was_altered() {
    let graph = corpus::build_graph(&fx().m, &fx()._dir.path().join("lossy.db"));
    let db = lanternfish_server::deps::DepsDb::open(&graph).unwrap();
    let c = core_on(Toolset::new(Arm::Full, Some(db)).unwrap());
    let args = |q: &str| json!({"terms": {"a": {"query": q}}, "expr": "a"});
    let (v, t) = call(&c, "search_sets", args("LATINMARK"));
    flagged(&v["results"]["matched"][0]["terms"]["a"], &t);
    let (v, t) = call(&c, "search_sets", args("REALMARK"));
    plain(&v, &t);
    let (v, _) = call(&c, "search_sets", args("\u{FFFD}"));
    assert!(v["query_note"].is_string(), "{v}");
}

#[test]
fn a_snippet_with_the_replacement_character_gets_the_note() {
    let c = core();
    let (v, t) = call(
        &c,
        "where_else",
        json!({"target": {"snippet": "// caf\u{FFFD} LATINMARK"}}),
    );
    assert_eq!(v["complete"], json!(true), "{v}");
    assert!(v["query_note"].is_string(), "{v}");
    assert!(t.contains("note: the query holds U+FFFD"), "{t}");
}

#[test]
fn a_claim_with_the_replacement_character_gets_the_note() {
    let claim =
        |q: &str| json!({"claims": [{"kind": "contains", "repo": REPO, "subject": {"query": q}}]});
    let graph = corpus::build_graph(&fx().m, &fx()._dir.path().join("claims.db"));
    let db = lanternfish_server::deps::DepsDb::open(&graph).unwrap();
    let c = core_on(Toolset::new(Arm::Full, Some(db)).unwrap());
    let (v, _) = call(&c, "verify_claims", claim("caf\u{FFFD} LATINMARK"));
    assert!(v["query_note"].is_string(), "{v}");
    let (v, _) = call(&c, "verify_claims", claim("LATINMARK"));
    assert!(v.get("query_note").is_none(), "{v}");
}

/// The Zoekt form carries base64, so it gives the file's own bytes, as
/// Zoekt does: nothing is altered and nothing needs saying.
#[test]
fn api_search_gives_the_files_own_bytes() {
    let body = json!({"Q": "LATINMARK", "Opts": {"NumContextLines": 1}});
    let r = zoekt_api::api_search(
        &core(),
        &Principal::user("alice"),
        body.to_string().as_bytes(),
        CancelToken::new(),
    );
    let v: Value = serde_json::from_slice(&r.body).unwrap();
    let l = &v["Result"]["Files"][0]["LineMatches"][0];
    let b64 = |b: &[u8]| json!(zoekt_api::base64(b));
    assert_eq!(l["Line"], b64(b"// caf\xe9 LATINMARK\n"), "{v}");
    assert_eq!(l["After"], b64(b"func Latin() {} // \xe9\n"), "{v}");
}

/// The hidden repo holds a match on an altered line; the answers do not
/// change by a byte when it does not match at all.
#[test]
fn nothing_is_said_of_hidden_text() {
    let c = core();
    let (v, t) = call(&c, "search_code", json!({"query": "HIDDENMARK"}));
    let (w, u) = call(&c, "search_code", json!({"query": "ABSENTMARK"}));
    plain(&v, &t);
    let strip = |mut v: Value| {
        v["snapshot"] = json!("");
        v
    };
    assert_eq!(strip(v), strip(w));
    let head = |t: &str| t.split("snapshot: ").next().unwrap().to_string();
    assert_eq!(head(&t), head(&u));
}

#[test]
fn the_pages_say_their_text_was_altered() {
    let s = serve(core(), tokens(), None, |_| {});
    let cookie = s.sign_in(ALICE);
    let commit = main_commit();
    let get = |path: &str| {
        let r = s.get(path, Some(&cookie), &[]);
        assert_eq!(r.status, 200, "{path}: {}", r.text());
        r.text()
    };
    let repo = enc(REPO);
    for (path, n) in [
        ("/search?q=LATINMARK".to_string(), 1),
        (format!("/file?repo={repo}&path=latin.go"), 1),
        (format!("/tree?repo={repo}"), 1),
        (
            format!("/compare?repo={repo}&base=old&head=main&path=latin.go"),
            1,
        ),
        (format!("/commit?repo={repo}&commit={commit}&patch=true"), 3),
        (format!("/blame?repo={repo}&path=latin.go"), 1),
        (format!("/symbol?sym=Latin&repo={repo}"), 1),
        ("/search?q=PLAINMARK".to_string(), 0),
        ("/search?q=REALMARK".to_string(), 0),
        (format!("/file?repo={repo}&path=real.txt"), 0),
        (format!("/blame?repo={repo}&path=real.txt"), 0),
    ] {
        let t = get(&path);
        assert_eq!(t.matches(WORDS).count(), n, "{path}: {t}");
    }
    let t = get(&format!("/search?q={}", enc("\u{FFFD}")));
    assert!(t.contains("the query holds U+FFFD"), "{t}");
}
