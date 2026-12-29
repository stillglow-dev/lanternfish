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

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};

use corpus::make_corpus_bytes;
use lanternfish_core::{Engine, HashAlgo, Manifest, RefEntry, RepoEntry};
use lanternfish_index::SpikeEngine;
use lanternfish_index::nav::NavBuild;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig, RunOpts};
use lanternfish_server::history::HistoryConfig;
use lanternfish_server::principal::Principal;
use lanternfish_server::search_code::{SearchCodeArgs, compile};
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::toolset::{ARMS, Arm, Toolset};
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
    m: Manifest,
    snap: Arc<dyn IndexSnapshot>,
}

fn fx() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| {
        let m = web::cached::manifest("enc", |d| {
            make_corpus_bytes(
                d,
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
            )
        });
        fixture(m)
    })
}

/// The engine of every index here.
fn engine() -> SpikeEngine {
    SpikeEngine::legacy_d2().with_nav(NavBuild::in_process())
}

/// `m`, indexed with navigation data, once for the binary.
fn fixture(m: Manifest) -> Fx {
    let idx = web::cached::index_with(&m, "idx-nav", engine);
    open_fixture(m, &idx)
}

/// [`fixture`] for one test alone, under `dir`.
fn own_fixture(m: Manifest, dir: &Path) -> Fx {
    let idx = dir.join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    engine().index(&m, &idx).unwrap();
    open_fixture(m, &idx)
}

/// The dependency graph over a corpus of the binary.
fn graph(f: &Fx) -> std::path::PathBuf {
    web::cached::graph(&f.m, |p| {
        corpus::build_graph(&f.m, p);
    })
}

fn open_fixture(m: Manifest, idx: &Path) -> Fx {
    let snap = SpikeSnapshot::open(&m, idx, 1)
        .unwrap()
        .with_nav(NavBuild::in_process().scheme())
        .unwrap();
    Fx {
        m,
        snap: Arc::new(snap),
    }
}

const PATCHED: &str = "patched.txt";
const COORDINATE: &str = "maven:org.example:gadget";

/// Navigation rows whose symbol does not start where the raw line's offset
/// falls in the shown text; the third holds the name twice within the
/// offsets' uncertainty, the fourth a name that overlaps itself, the last a
/// name twice, further apart than that uncertainty.
const NAV: &[u8] = b"package p\n\n\
    /* \xe9\xe9\xe9 */ func Shifted() {}\n\
    /* \xef\xbf\xbd\xe9 */ func Mixed() {}\n\
    /* \xe9\xe9\xe9\xe9\xe9\xe9\xe9\xe9 */ func Q(Q int) {}\n\
    \xe9\xe9x::x::x\xe9\xe9\n\
    \xe9 Twice Twice\n";

/// A second corpus, all of it visible: `h/more`, and `h/moved`, whose one
/// file had a path that is not UTF-8 before it was renamed.
fn more() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| {
        let m = web::cached::manifest("more", |root| {
            // The altered byte is past the first window of the file page.
            let mut tail = "line\n".repeat(700).into_bytes();
            tail.extend_from_slice(b"\xe9\n");
            let mut patched = b"caf\xe9\n".to_vec();
            patched.extend_from_slice("filler\n".repeat(400).as_bytes());
            let pom = b"<project>\n<!-- caf\xe9 org.example:gadget -->\n</project>\n";
            let mut m = make_corpus_bytes(
                root,
                "more",
                vec![(
                    "h/more",
                    "main",
                    vec![
                        (
                            "main",
                            vec![
                                ("nav.go", NAV.to_vec()),
                                (PATCHED, patched),
                                ("pom.xml", pom.to_vec()),
                                ("tail.txt", tail.clone()),
                            ],
                        ),
                        ("old", vec![("tail.txt", tail)]),
                    ],
                )],
            );
            m.repos.push(moved(root));
            m
        });
        fixture(m)
    })
}

/// `h/moved`: `caf\xe9.txt`, then renamed to `new.txt` with one line
/// changed.
fn moved(root: &Path) -> RepoEntry {
    let body = |second: &str| format!("one\n{second}\nthree\nfour\nfive\nsix\n");
    let who = "committer t <t@example.test> 1767225600 +0000\ndata 1\nc\n";
    let file = |name: &str, b: &str| format!("M 100644 inline {name}\ndata {}\n{b}\n", b.len());
    let script = format!(
        "commit refs/heads/main\nmark :1\n{who}{}\
         commit refs/heads/main\nmark :2\n{who}from :1\nD \"caf\\351.txt\"\n{}done\n",
        file("\"caf\\351.txt\"", &body("two")),
        file("new.txt", &body("2")),
    );
    imported(root, "moved", &["main"], &script)
}

/// `h/<name>` with the given branches, written by `git fast-import`: it can
/// name any author, and any path (not every file system can hold them all).
fn imported(root: &Path, name: &str, branches: &[&str], script: &str) -> RepoEntry {
    let dir = format!("{name}.git");
    let mirror = root.join(&dir);
    corpus::git(root, &["init", "-q", "--bare", &dir]);
    let path = root.join(format!("{name}.import"));
    std::fs::write(&path, script).unwrap();
    let ok = Command::new("git")
        .current_dir(&mirror)
        .args(["fast-import", "--quiet", "--done"])
        .stdin(Stdio::from(std::fs::File::open(&path).unwrap()))
        .status()
        .unwrap();
    assert!(ok.success());
    corpus::git(&mirror, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    RepoEntry {
        repo_id: format!("h/{name}"),
        host: "h".into(),
        clone_url: format!("https://h.invalid/{name}.git"),
        hash_algo: HashAlgo::default(),
        default_branch: "refs/heads/main".into(),
        refs: branches
            .iter()
            .map(|b| RefEntry {
                commit: corpus::git(&mirror, &["rev-parse", &format!("refs/heads/{b}")]),
                root_tree: corpus::git(
                    &mirror,
                    &["rev-parse", &format!("refs/heads/{b}^{{tree}}")],
                ),
                name: format!("refs/heads/{b}"),
            })
            .collect(),
        mirror_path: mirror,
    }
}

const HELD: &str = "h/held";
/// The author of every commit of [`HELD`], and what its paths hold.
const AUTHOR: &str = "D\u{FFFD}";

/// `h/held`, whose paths, text and authors hold the character U+FFFD
/// itself, so a query that holds it finds rows.
fn held() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| {
        let m = web::cached::manifest("held", |root| {
            let mut m = make_corpus_bytes(root, "held", Vec::new());
            m.repos.push(held_repo(root));
            m
        });
        fixture(m)
    })
}

/// Six commits on `main`; `old` is the first.
fn held_repo(root: &Path) -> RepoEntry {
    let mut script = String::new();
    for n in 1..=6 {
        let from = if n == 1 {
            String::new()
        } else {
            format!("from :{}\n", n - 1)
        };
        let who = format!("{AUTHOR} <d@example.test> {} +0000", 1_767_225_600 + n);
        script += &format!(
            "commit refs/heads/main\nmark :{n}\nauthor {who}\ncommitter {who}\ndata 1\nc\n{from}"
        );
        let mut file = |path: &str, body: &str| {
            script += &format!("M 100644 inline {path}\ndata {}\n{body}\n", body.len());
        };
        file("n.txt", &format!("{n}\n"));
        if n == 1 {
            let dep = "<groupId>org.example</groupId><artifactId>gadget</artifactId>";
            let pom = format!(
                "<project><modelVersion>4.0.0</modelVersion><groupId>org.example</groupId>\
                 <artifactId>held</artifactId><version>1</version><dependencies><dependency>\
                 {dep}<version>1.0</version></dependency></dependencies></project>\n"
            );
            file("pom.xml", &pom);
        } else if n == 2 {
            file("d\u{FFFD}/a\u{FFFD}.txt", REAL);
            file("d\u{FFFD}/b\u{FFFD}.txt", REAL);
        }
    }
    script += "reset refs/heads/old\nfrom :1\n\ndone\n";
    imported(root, "held", &["main", "old"], &script)
}

/// `held()` with history on and the given limits.
fn held_core(budgets: Budgets, history: HistoryConfig) -> Core {
    let now = ManualClock::fixed().now();
    Core::with_config(
        Arc::new(StaticSource::new(held().snap.clone())),
        Arc::new(RefSetVisibility::from_rules([("alice", &["h/*"][..])], now).unwrap()),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: tools_on(),
            budgets,
            history,
            ..Default::default()
        },
    )
}

fn core_of(f: &Fx, visible: &[&str], toolset: Toolset, budgets: Budgets) -> Core {
    let now = ManualClock::fixed().now();
    let vis = RefSetVisibility::from_rules([("alice", visible)], now).unwrap();
    Core::with_config(
        Arc::new(StaticSource::new(f.snap.clone())),
        Arc::new(vis),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset,
            budgets,
            ..Default::default()
        },
    )
}

fn core_on(toolset: Toolset) -> Core {
    core_of(fx(), &["h/enc"], toolset, Budgets::default())
}

fn tools_on() -> Toolset {
    Toolset::default()
        .with_nav(true)
        .unwrap()
        .with_history(true)
        .unwrap()
}

fn core() -> Core {
    core_on(tools_on())
}

fn more_core(budgets: Budgets) -> Core {
    core_of(more(), &["h/*"], tools_on(), budgets)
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
    let graph = graph(fx());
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
    let graph = graph(fx());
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

/// The file page joins windows of 500 lines; the altered line is in the
/// second.
#[test]
fn a_file_page_says_what_a_later_window_said() {
    let s = serve(more_core(Budgets::default()), tokens(), None, |_| {});
    let cookie = s.sign_in(ALICE);
    let url = format!("/file?repo={}&path=tail.txt", enc("h/more"));
    let t = s.get(&url, Some(&cookie), &[]).text();
    assert_eq!(t.matches(WORDS).count(), 1, "{t}");
}

#[test]
fn a_patch_left_out_is_not_marked() {
    let args = json!({"repo": "h/more", "base": "old", "head": "main",
                      "path_glob": PATCHED, "patch": true});
    let (v, t) = call(
        &more_core(Budgets::default()),
        "compare_revisions",
        args.clone(),
    );
    flagged(&v["results"]["changes"][0], &t);
    let small = Budgets {
        response_bytes: 1000,
        ..Budgets::default()
    };
    let (v, t) = call(&more_core(small), "compare_revisions", args);
    let row = &v["results"]["changes"][0];
    assert_eq!(row["reason"], json!("budget"), "{v}");
    assert_eq!(row["patch"], Value::Null, "{v}");
    plain(&v, &t);
}

#[test]
fn a_set_row_of_a_file_is_marked_and_a_cut_is_not_an_alteration() {
    let graph = graph(fx());
    let db = lanternfish_server::deps::DepsDb::open(&graph).unwrap();
    let c = core_on(Toolset::new(Arm::Full, Some(db)).unwrap());
    let args = |q: &str, within: &str| json!({"terms": {"a": {"query": q}}, "expr": "a", "within": within});
    let (v, t) = call(&c, "search_sets", args("LATINMARK", "file"));
    flagged(&v["results"]["matched"][0], &t);
    // The line's invalid byte lies past the cut: only the mark that ends
    // the cut text is not the file's own.
    for within in ["file", "ref"] {
        let (v, t) = call(&c, "search_sets", args("CUTMARK", within));
        assert!(v.to_string().contains('…'), "{v}");
        plain(&v, &t);
    }
}

#[test]
fn an_explained_query_with_the_replacement_character_gets_the_note() {
    let c = core();
    let (v, t) = call(&c, "explain_query", json!({"query": "caf\u{FFFD}"}));
    assert!(v["query_note"].is_string(), "{v}");
    assert!(t.contains("note: the query holds U+FFFD"), "{t}");
    let (v, _) = call(&c, "explain_query", json!({"query": "caf"}));
    assert!(v.get("query_note").is_none(), "{v}");
}

#[test]
fn a_line_of_the_dependency_text_sweep_says_it_was_altered() {
    let graph = graph(more());
    let db = lanternfish_server::deps::DepsDb::open(&graph).unwrap();
    let c = core_of(
        more(),
        &["h/*"],
        Toolset::new(Arm::Deps1Union, Some(db)).unwrap(),
        Budgets::default(),
    );
    let (v, t) = call(&c, "lf_deps_dependents", json!({"coordinate": COORDINATE}));
    let rows = &v["results"]["text_candidates"]["rows"];
    assert_eq!(rows.as_array().map(Vec::len), Some(1), "{v}");
    flagged(&rows[0], &t);
}

#[test]
fn a_symbol_with_the_replacement_character_gets_the_note() {
    let c = more_core(Budgets::default());
    for tool in ["lf_nav_definitions", "lf_nav_references"] {
        let (v, t) = call(&c, tool, json!({"symbol": "Shif\u{FFFD}"}));
        assert_eq!(v["results"]["results"], json!([]), "{v}");
        assert_eq!(v["complete"], json!(true), "{v}");
        assert!(v["query_note"].is_string(), "{v}");
        assert!(t.contains("note: the query holds U+FFFD"), "{t}");
        let (v, _) = call(&c, tool, json!({"symbol": "Shifted"}));
        assert!(v.get("query_note").is_none(), "{v}");
    }
}

/// `col_start` and `col_end` are offsets in the raw line; the page marks
/// the name in the text it shows, or nothing when it cannot tell which:
/// the second `Q` could be either.
#[test]
fn the_symbol_page_marks_the_symbol_after_an_altered_byte() {
    let s = serve(more_core(Budgets::default()), tokens(), None, |_| {});
    let cookie = s.sign_in(ALICE);
    for (sym, rows, marked) in [
        ("Shifted", 1, "func <mark>Shifted</mark>() {}"),
        ("Mixed", 1, "func <mark>Mixed</mark>() {}"),
        ("Q", 2, "func <mark>Q</mark>(Q int) {}"),
    ] {
        let url = format!("/symbol?sym={sym}&repo={}", enc("h/more"));
        let t = s.get(&url, Some(&cookie), &[]).text();
        assert_eq!(t.matches("<tr class=\"r\"").count(), rows, "{t}");
        assert_eq!(t.matches("<mark>").count(), 1, "{sym}: {t}");
        assert!(t.contains(marked), "{sym}: {t}");
    }
}

#[test]
fn blame_says_an_old_path_was_altered() {
    let c = more_core(Budgets::default());
    let (v, _) = call(&c, "blame", json!({"repo": "h/moved", "path": "new.txt"}));
    let lines = v["results"]["lines"].as_array().unwrap();
    assert_eq!(lines[0]["orig_path"], json!("caf\u{FFFD}.txt"), "{v}");
    assert_eq!(lines[0]["orig_path_lossy"], json!(true), "{v}");
    assert!(lines[1].get("orig_path").is_none(), "{v}");
    assert!(lines[1].get("orig_path_lossy").is_none(), "{v}");
    let commit = lines[1]["commit"].as_str().unwrap();
    let previous = &v["results"]["commits"][commit]["previous"];
    assert_eq!(previous["path"], json!("caf\u{FFFD}.txt"), "{v}");
    assert_eq!(previous["path_lossy"], json!(true), "{v}");
    let s = serve(c, tokens(), None, |_| {});
    let cookie = s.sign_in(ALICE);
    let url = format!("/blame?repo={}&path=new.txt", enc("h/moved"));
    let t = s.get(&url, Some(&cookie), &[]).text();
    assert!(t.contains("path not valid UTF-8"), "{t}");
}

/// `files` in one repository, and a server over it.
fn server_over(files: Vec<(&'static str, Vec<u8>)>) -> (Fx, impl Fn(&Fx, Budgets) -> Core) {
    let dir = web::fixture_dir();
    let m = make_corpus_bytes(
        &dir.join("mirrors"),
        "one",
        vec![("h/one", "main", vec![("main", files)])],
    );
    let open = |f: &Fx, b: Budgets| core_of(f, &["h/*"], tools_on(), b);
    (own_fixture(m, &dir), open)
}

fn leaked(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

/// The note is part of the answer: its bytes come out of the limit, so an
/// answer that is full holds a row less, not more bytes. Every limit in a
/// range is tried, for a row may leave room by chance.
#[test]
fn the_query_note_counts_against_the_response_limit() {
    let files = (0..60)
        .map(|i| {
            let text = format!("Shif\u{FFFD} {i}\n");
            (leaked(format!("d{i:02}/f\u{FFFD}.txt")), text.into_bytes())
        })
        .collect();
    let (f, open) = server_over(files);
    let calls = [
        ("search_code", json!({"query": "Shif\u{FFFD}", "k": 60})),
        (
            "search_code",
            json!({"query": "Shif\u{FFFD}", "k": 60, "mode": "files"}),
        ),
        (
            "lf_nav_references",
            json!({"symbol": "Shif\u{FFFD}", "limit": 60}),
        ),
        (
            "where_else",
            json!({"target": {"snippet": "Shif\u{FFFD}"}, "k": 60}),
        ),
        ("glob", json!({"pattern": "**/f\u{FFFD}.txt", "k": 60})),
    ];
    for (tool, args) in calls {
        for response_bytes in (3000..3400).step_by(20) {
            let c = open(
                &f,
                Budgets {
                    response_bytes,
                    ..Budgets::default()
                },
            );
            let (v, t) = call(&c, tool, args.clone());
            let r = &v["results"];
            let rows = [&r["results"], &r["occurrences"], r]
                .into_iter()
                .find(|r| r.is_array())
                .unwrap();
            let n = rows.as_array().unwrap().len();
            assert!((2..60).contains(&n), "{tool}: {n} rows");
            assert_eq!(v["complete"], json!(false), "{tool}");
            let note = v["query_note"].as_str().unwrap();
            assert!(t.contains(note), "{tool}: {t}");
            let bytes = rows.to_string().len() + note.len();
            assert!(
                bytes <= response_bytes,
                "{tool}: {bytes} bytes, over {response_bytes}"
            );
        }
    }
}

/// The same for the row of an answer that holds one row only: it stops its
/// lines sooner.
#[test]
fn the_only_row_of_an_answer_leaves_room_for_the_query_note() {
    let text = "Shif\u{FFFD}\n".repeat(8_000).into_bytes();
    let (f, open) = server_over(vec![("f.txt", text)]);
    for response_bytes in (70_000..70_200).step_by(20) {
        let budgets = Budgets {
            response_bytes,
            ..Budgets::default()
        };
        let args = json!({"query": "Shif\u{FFFD}"});
        let (v, _) = call(&open(&f, budgets), "search_code", args);
        assert!(v["results"][0]["lines_omitted"].as_u64() > Some(0), "{v}");
        let note = v["query_note"].as_str().unwrap();
        let bytes = v["results"].to_string().len() + note.len();
        assert!(bytes <= response_bytes, "{bytes}, over {response_bytes}");
    }
}

/// The navigation tools have fixed limits for the structured rows, for all
/// of a detailed answer and for the concise text. An answer with the most
/// rows that are not cut keeps to them with its note.
#[test]
fn the_query_note_counts_against_the_limits_of_a_navigation_answer() {
    const ROWS: usize = 200;
    // A control character takes six bytes in JSON and one in the text: it
    // decides which limit comes first.
    // Lines of several lengths, for a row may leave room by chance.
    let kinds = [
        ("\u{1}", 60, "concise", false),
        ("x", 300, "concise", true),
        ("x", 150, "detailed", false),
    ];
    let of = |(c, n, format, text): (&str, usize, _, _), more| (c.repeat(n + more), format, text);
    let all = kinds.iter().flat_map(|k| (0..10).map(|more| of(*k, more)));
    for (filler, format, text_first) in all {
        let line = format!("Shif\u{FFFD} {filler}\n");
        let (f, open) = server_over(vec![("f.txt", line.repeat(ROWS).into_bytes())]);
        let c = open(
            &f,
            Budgets {
                line_bytes: 1 << 10,
                response_bytes: 1 << 20,
                ..Budgets::default()
            },
        );
        let ask = |limit: usize| {
            let args = json!({"symbol": "Shif\u{FFFD}", "limit": limit, "response_format": format});
            call(&c, "lf_nav_references", args).0
        };
        let whole =
            |v: &Value, limit: usize| v["results"]["results"].as_array().unwrap().len() == limit;
        let (mut most, mut over) = (1, ROWS);
        assert!(!whole(&ask(over), over), "{format} {text_first}");
        while over - most > 1 {
            let mid = (most + over) / 2;
            match whole(&ask(mid), mid) {
                true => most = mid,
                false => over = mid,
            }
        }
        let v = ask(most);
        let note = v["query_note"].as_str().unwrap().len();
        let rows = v["results"].to_string().len() + note;
        let text = lanternfish_server::nav_text::concise("lf_nav_references", &v["results"]);
        let text = text.len() + note;
        let at = format!("{format} {text_first}: {most} rows, {rows} and {text} bytes");
        let near = |n: usize, limit: usize| n <= limit && n + 1_000 > limit;
        use lanternfish_server::{deps, nav_text};
        match (format, text_first) {
            ("concise", false) => assert!(near(rows, deps::MAX_STRUCTURED_BYTES), "{at}"),
            ("concise", true) => assert!(near(text, nav_text::MAX_CONCISE_BYTES), "{at}"),
            _ => assert!(near(rows, deps::MAX_RESULT_BYTES), "{at}"),
        }
    }
}

/// The search page asks for the places of the matches. The lines keep
/// their own bytes all the same.
#[test]
fn lines_with_match_spans_keep_their_own_bytes() {
    let c = more_core(Budgets::default());
    let ctx = c.begin(&Principal::user("alice"), None).unwrap();
    let scope = ctx.scope_where(None, None, &|_| true).unwrap();
    let args: SearchCodeArgs = serde_json::from_value(json!({"query": "Shifted"})).unwrap();
    let program = compile(&args).unwrap().program;
    for spans in [None, Some(10)] {
        let o = ctx
            .run_spans(&program, &scope, &RunOpts::new(Some(5)), spans)
            .unwrap();
        let g = &o.groups[0];
        assert_eq!(g.spans.is_some(), spans.is_some());
        let raw: Vec<(u64, &[u8])> = g.raw_lines.iter().collect();
        let line = NAV.split(|b| *b == b'\n').nth(2).unwrap();
        assert_eq!(raw, [(3, line)], "{spans:?}");
    }
}

/// A commit search and `list_commits` look for an author; a commit search
/// also gets the note when another part of its query holds the character.
#[test]
fn an_author_with_the_replacement_character_gets_the_note() {
    let c = core();
    let zoekt = |q: &str| json!({"query": q, "syntax": "zoekt"});
    let structured = |a: &str| json!({"query": "", "history": "commits", "author": a});
    let list = |a: &str| json!({"repo": REPO, "author": a});
    for (tool, bad, good) in [
        (
            "search_code",
            zoekt("type:commit author:D\u{FFFD}"),
            zoekt("type:commit author:D"),
        ),
        ("search_code", structured("D\u{FFFD}"), structured("D")),
        (
            "explain_query",
            zoekt("type:commit author:D\u{FFFD}"),
            zoekt("type:commit author:D"),
        ),
        ("list_commits", list("D\u{FFFD}"), list("D")),
        (
            "search_code",
            zoekt("type:commit repo:\u{FFFD}"),
            zoekt("type:commit repo:enc"),
        ),
    ] {
        let (v, t) = call(&c, tool, bad);
        assert_eq!(v["complete"], json!(true), "{v}");
        assert!(v["query_note"].is_string(), "{v}");
        assert!(t.contains("note: the query holds U+FFFD"), "{t}");
        let (v, _) = call(&c, tool, good);
        assert!(v.get("query_note").is_none(), "{v}");
    }
}

/// The note of a commit search is a rule on the query: a caller who sees
/// nothing, and one whose scope names a hidden repository, get the same.
#[test]
fn the_note_of_a_commit_search_does_not_depend_on_what_is_hidden() {
    let args = |r: &str| {
        json!({"query": "", "history": "commits", "author": "\u{FFFD}",
               "scope": {"repos": [r]}})
    };
    let one = core_of(fx(), &["h/enc"], tools_on(), Budgets::default());
    let none = core_of(fx(), &["h/none"], tools_on(), Budgets::default());
    let note = |c: &Core, r: &str| call(c, "search_code", args(r)).0["query_note"].clone();
    let want = note(&one, REPO);
    assert!(want.is_string());
    for r in ["h/hidden", "h/absent"] {
        assert_eq!(note(&one, r), want, "{r}");
        assert_eq!(note(&none, r), want, "{r}");
    }
}

/// The error object of a refused call, and its text.
fn refused(core: &Core, tool: &str, args: &Value) -> (Value, String) {
    let who = Principal::user("alice");
    let e = tools::call(core, &who, tool, args, CancelToken::new())
        .map(|o| o.structured)
        .expect_err(tool);
    (e.to_json()["error"].clone(), tools::error_text(&e))
}

/// A search that `on_incomplete: "error"` refuses says of the query what the
/// answer would have said, on every tool that looks for text. The note is the
/// query's alone: a hidden repository gives the error that an absent one does.
#[test]
fn a_refused_answer_keeps_the_note() {
    let c = core();
    let zoekt = |q: &str| json!({"query": q, "syntax": "zoekt"});
    for (tool, bad, good) in [
        (
            "search_code",
            json!({"query": "caf\u{FFFD}", "syntax": "pattern"}),
            json!({"query": "caf", "syntax": "pattern"}),
        ),
        (
            "search_code",
            zoekt("type:commit author:D\u{FFFD}"),
            zoekt("type:commit author:D"),
        ),
        (
            "glob",
            json!({"pattern": "caf\u{FFFD}.txt"}),
            json!({"pattern": "caf.txt"}),
        ),
        (
            "where_else",
            json!({"target": {"snippet": "caf\u{FFFD}"}}),
            json!({"target": {"snippet": "caf"}}),
        ),
        (
            "lf_nav_references",
            json!({"symbol": "caf\u{FFFD}"}),
            json!({"symbol": "caf"}),
        ),
    ] {
        // No such branch: `unknown_ref` makes every answer short.
        let on = |a: &Value, repo: &str, mode: &str| {
            let mut a = a.clone();
            a["refs"] = json!(["refs/heads/nope"]);
            a["on_incomplete"] = json!(mode);
            let at = if tool == "lf_nav_references" {
                "repos"
            } else {
                "scope"
            };
            a[at] = if at == "repos" {
                json!([repo])
            } else {
                json!({"repos": [repo]})
            };
            a
        };
        let (shown, _) = call(&c, tool, on(&bad, REPO, "disclose"));
        assert_eq!(shown["complete"], json!(false), "{tool}: {shown}");
        assert!(shown["query_note"].is_string(), "{tool}: {shown}");
        let (e, text) = refused(&c, tool, &on(&bad, REPO, "error"));
        assert_eq!(e["code"], json!("incomplete"), "{tool}: {e}");
        assert_eq!(e["query_note"], shown["query_note"], "{tool}: {e}");
        assert!(text.contains("U+FFFD"), "{tool}: {text}");
        let (e, _) = refused(&c, tool, &on(&good, REPO, "error"));
        assert_eq!(e["code"], json!("incomplete"), "{tool}: {e}");
        assert!(e.get("query_note").is_none(), "{tool}: {e}");

        let of = |repo: &str| {
            let (e, _) = refused(&c, tool, &on(&bad, repo, "error"));
            assert!(e["query_note"].is_string(), "{tool} {repo}: {e}");
            e.to_string().replace(repo, "R")
        };
        assert_eq!(of("h/hidden"), of("h/absent"), "{tool}");
    }
}

/// A commit search whose scope alone does not fit the response is refused in
/// both modes, with the note, whatever the scope names that is hidden.
#[test]
fn a_commit_search_that_cannot_fit_keeps_the_note() {
    let budgets = Budgets {
        response_bytes: 64,
        ..Budgets::default()
    };
    let c = core_of(fx(), &["h/enc"], tools_on(), budgets);
    let args = |author: &str, repo: &str| json!({"query": "", "history": "commits", "author": author, "scope": {"repos": [repo]}});
    let (e, _) = refused(&c, "search_code", &args("D\u{FFFD}", REPO));
    assert_eq!(e["code"], json!("invalid_argument"), "{e}");
    assert!(e["query_note"].is_string(), "{e}");
    let (e, _) = refused(&c, "search_code", &args("D", REPO));
    assert_eq!(e["code"], json!("invalid_argument"), "{e}");
    assert!(e.get("query_note").is_none(), "{e}");
    let of = |repo| refused(&c, "search_code", &args("\u{FFFD}", repo));
    let (hidden, absent) = (of("h/hidden"), of("h/absent"));
    assert!(hidden.0["query_note"].is_string(), "{hidden:?}");
    assert_eq!(hidden, absent);
}

/// `glob` looks for text in paths, and a path copied from `blame` can be
/// altered.
#[test]
fn a_path_pattern_with_the_replacement_character_gets_the_note() {
    let c = core();
    let (v, t) = call(&c, "glob", json!({"pattern": "caf\u{FFFD}.txt"}));
    assert_eq!(v["results"], json!([]), "{v}");
    assert!(v["query_note"].is_string(), "{v}");
    assert!(t.contains("note: the query holds U+FFFD"), "{t}");
    let (v, _) = call(&c, "glob", json!({"pattern": "caf.txt"}));
    assert!(v.get("query_note").is_none(), "{v}");
}

/// The pages of the browse family show the note too, in the open: their
/// panel is folded when the answer is complete.
#[test]
fn the_symbol_and_find_pages_show_the_note() {
    let s = serve(core(), tokens(), None, |_| {});
    let cookie = s.sign_in(ALICE);
    for (path, noted) in [
        (format!("/symbol?sym={}", enc("Lat\u{FFFD}")), true),
        (
            format!("/symbol?kind=references&sym={}", enc("Lat\u{FFFD}")),
            true,
        ),
        ("/symbol?sym=Latin".to_string(), false),
        (format!("/find?q={}", enc("caf\u{FFFD}")), true),
        ("/find?q=plain".to_string(), false),
    ] {
        let r = s.get(&path, Some(&cookie), &[]);
        let t = r.text();
        assert_eq!(r.status, 200, "{path}: {t}");
        let n = t.matches("the query holds U+FFFD").count();
        assert_eq!(n, usize::from(noted), "{path}: {t}");
        if noted {
            let (head, _) = t.split_once("the query holds U+FFFD").unwrap();
            let folded = head.matches("<details").count() - head.matches("</details>").count();
            assert_eq!(folded, 0, "{path}: {t}");
        }
    }
}

/// A run cut for want of room says so and keeps the marks and the note.
#[test]
fn an_answer_cut_by_the_room_for_results_keeps_the_marks_and_the_note() {
    let files = (0..20)
        .map(|i| {
            let text = format!("mark \u{FFFD} {i} ").into_bytes();
            (
                leaked(format!("d{i:02}/f.txt")),
                [&text[..], b"\xe9\n"].concat(),
            )
        })
        .collect();
    let (f, open) = server_over(files);
    let c = open(
        &f,
        Budgets {
            held_bytes: 1500,
            ..Budgets::default()
        },
    );
    for order in ["canonical", "rank"] {
        let (v, t) = call(
            &c,
            "search_code",
            json!({"query": "mark \u{FFFD}", "syntax": "pattern", "k": null, "order": order}),
        );
        let rows = v["results"].as_array().unwrap();
        assert!((1..20).contains(&rows.len()), "{v}");
        assert!(rows.iter().all(|r| r["text_lossy"] == json!(true)), "{v}");
        assert_eq!(v["truncation_reason"]["kind"], "budget", "{v}");
        assert!(t.contains(v["query_note"].as_str().unwrap()), "{t}");
    }
}

/// The only row of a page stops its lines at the limit. The mark is about
/// the lines that are left.
#[test]
fn a_row_that_stops_its_lines_is_marked_for_the_lines_it_shows() {
    let file = |altered: usize| -> Vec<u8> {
        (0..2000)
            .flat_map(|i| {
                let end: &[u8] = if i == altered { b"\xe9\n" } else { b"\n" };
                let mut l = format!("Needle {i} {}", "z".repeat(200)).into_bytes();
                l.extend_from_slice(end);
                l
            })
            .collect()
    };
    for (altered, marked) in [(0, true), (1999, false)] {
        let (f, open) = server_over(vec![("f.txt", file(altered))]);
        let (v, _) = call(
            &open(&f, Budgets::default()),
            "search_code",
            json!({"query": "Needle", "lines_per_file": 100_000}),
        );
        let row = &v["results"][0];
        assert!(row["lines_omitted"].as_u64() > Some(0), "{v}");
        assert_eq!(row["text_lossy"] == json!(true), marked, "line {altered}");
    }
}

/// The reply holds a line's own bytes, so those count, not the up to three
/// times longer text that other tools show.
#[test]
fn api_search_counts_the_bytes_it_sends() {
    let line = |i: usize| {
        let mut l = b"needle ".to_vec();
        l.extend(std::iter::repeat_n(b'\xe9', 3000));
        (leaked(format!("d{i}/f.txt")), l)
    };
    let (f, open) = server_over((0..10).map(line).collect());
    let status = |held_bytes: usize| {
        let c = open(
            &f,
            Budgets {
                held_bytes,
                ..Budgets::default()
            },
        );
        let alice = Principal::user("alice");
        let r = zoekt_api::api_search(&c, &alice, br#"{"Q": "needle"}"#, CancelToken::new());
        (r.status, r.body.len())
    };
    let (ok, sent) = status(usize::MAX);
    assert_eq!(ok, 200);
    assert!((40_000..60_000).contains(&sent), "{sent} bytes");
    assert_eq!(status(80_000).0, 200);
    assert_eq!(status(sent / 2).0, 422);
}

/// `x::x` overlaps itself in `x::x::x`. Either place fits the second row's
/// offset, so it has no mark; the first row's can only be the first.
#[test]
fn a_name_that_overlaps_itself_is_not_marked_in_the_wrong_place() {
    let s = serve(more_core(Budgets::default()), tokens(), None, |_| {});
    let cookie = s.sign_in(ALICE);
    let url = format!("/symbol?sym={}&repo={}", enc("x::x"), enc("h/more"));
    let t = s.get(&url, Some(&cookie), &[]).text();
    assert_eq!(t.matches("<tr class=\"r\"").count(), 2, "{t}");
    assert_eq!(t.matches("<mark>").count(), 1, "{t}");
    assert!(t.contains("\u{FFFD}<mark>x::x</mark>::x\u{FFFD}"), "{t}");
}

/// Each row's offset fits one of the two places: a place before the raw
/// offset is not the row's, nor is one too far after it.
#[test]
fn a_name_twice_in_an_altered_line_is_marked_in_each_place() {
    let s = serve(more_core(Budgets::default()), tokens(), None, |_| {});
    let cookie = s.sign_in(ALICE);
    let url = format!("/symbol?sym=Twice&repo={}", enc("h/more"));
    let t = s.get(&url, Some(&cookie), &[]).text();
    assert_eq!(t.matches("<tr class=\"r\"").count(), 2, "{t}");
    for marked in [
        "\u{FFFD} <mark>Twice</mark> Twice",
        "\u{FFFD} Twice <mark>Twice</mark>",
    ] {
        assert_eq!(t.matches(marked).count(), 1, "{marked}: {t}");
    }
}

/// The line is cut between the two `Q`s: the one still shown fits both
/// rows' offsets, and nothing says which row it is, so neither is marked.
#[test]
fn a_name_in_a_cut_altered_line_is_not_marked() {
    let budgets = Budgets {
        line_bytes: 40,
        ..Budgets::default()
    };
    let s = serve(more_core(budgets), tokens(), None, |_| {});
    let cookie = s.sign_in(ALICE);
    let url = format!("/symbol?sym=Q&repo={}", enc("h/more"));
    let t = s.get(&url, Some(&cookie), &[]).text();
    assert_eq!(t.matches("<tr class=\"r\"").count(), 2, "{t}");
    assert!(t.contains("func Q"), "{t}");
    assert!(!t.contains("Q int"), "{t}");
    assert_eq!(t.matches("<mark>").count(), 0, "{t}");
}

#[track_caller]
fn noted(v: &Value) {
    assert!(v["query_note"].is_string(), "{v}");
}

/// A commit search and a `list_commits` call that find every commit of
/// [`HELD`].
fn held_commits() -> [(&'static str, Value); 2] {
    [
        (
            "search_code",
            json!({"query": format!("type:commit author:{AUTHOR}"), "syntax": "zoekt"}),
        ),
        ("list_commits", json!({"repo": HELD, "author": AUTHOR})),
    ]
}

/// The rows and the cursor of a commit page.
fn commit_page(tool: &str, v: &Value) -> (usize, Value) {
    let (rows, cursor) = match tool {
        "list_commits" => (&v["results"]["commits"], &v["results"]["cursor"]),
        _ => (&v["results"], &v["cursor"]),
    };
    (rows.as_array().unwrap().len(), cursor.clone())
}

/// The note is about the query, not about an empty answer.
#[test]
fn the_note_stays_when_rows_are_found() {
    let c = held_core(Budgets::default(), HistoryConfig::default());
    for (tool, args) in held_commits() {
        let (v, _) = call(&c, tool, args);
        assert_eq!(commit_page(tool, &v), (6, Value::Null), "{v}");
        assert_eq!(v["complete"], json!(true), "{v}");
        noted(&v);
    }
    // Whole, and cut by `k`.
    for (k, complete) in [(10, true), (1, false)] {
        let (v, _) = call(&c, "glob", json!({"pattern": "**/*\u{FFFD}.txt", "k": k}));
        assert_eq!(v["results"].as_array().unwrap().len(), k.min(2), "{v}");
        assert_eq!(v["complete"], json!(complete), "{v}");
        noted(&v);
    }
}

/// Every page of a commit search and of `list_commits`: the ones `k` cuts,
/// the last, and one that a deadline stopped before it found a row.
#[test]
fn every_commit_page_has_the_note() {
    let c = held_core(Budgets::default(), HistoryConfig::default());
    for (tool, mut args) in held_commits() {
        args["k"] = json!(4);
        let stop = CancelToken::deadline_after_checks(0);
        let first = tools::call(&c, &Principal::user("alice"), tool, &args, stop).unwrap();
        let mut v = first.structured;
        assert_eq!(v["complete"], json!(false), "{v}");
        assert_eq!(commit_page(tool, &v).0, 0, "{v}");
        noted(&v);
        for (rows, complete) in [(4, false), (2, true)] {
            args["cursor"] = commit_page(tool, &v).1;
            v = call(&c, tool, args.clone()).0;
            assert_eq!(commit_page(tool, &v).0, rows, "{v}");
            assert_eq!(v["complete"], json!(complete), "{v}");
            noted(&v);
        }
    }
}

#[test]
fn a_refused_commit_page_has_the_note() {
    let refused = |c: &Core, tool: &str, args: &Value| {
        let (v, _) = call(c, tool, args.clone());
        assert_eq!(v["complete"], json!(false), "{v}");
        assert_eq!(v["skipped"][0]["reason"], json!("budget"), "{v}");
        assert_eq!(commit_page(tool, &v), (0, Value::Null), "{v}");
        noted(&v);
    };
    for (tool, mut args) in held_commits() {
        args["k"] = json!(1);
        // No room to keep the walk for a next page.
        let bytes = HistoryConfig {
            spill_max_bytes: 1,
            ..Default::default()
        };
        refused(&held_core(Budgets::default(), bytes), tool, &args);
        // Another chain has the only place.
        let chains = HistoryConfig {
            spill_max_chains: 1,
            ..Default::default()
        };
        let c = held_core(Budgets::default(), chains);
        assert!(
            commit_page(tool, &call(&c, tool, args.clone()).0)
                .1
                .is_string()
        );
        refused(&c, tool, &args);
    }
    // The counts of 24 repositories do not fit.
    let mut m = held().m.clone();
    let one = m.repos[0].clone();
    m.repos = (10..34)
        .map(|n| RepoEntry {
            repo_id: format!("h/held-{n}"),
            ..one.clone()
        })
        .collect();
    let many = own_fixture(m, &web::fixture_dir());
    let small = Budgets {
        response_bytes: 1400,
        ..Budgets::default()
    };
    let [(tool, mut args), _] = held_commits();
    refused(&core_of(&many, &["h/*"], tools_on(), small), tool, &args);
    // Nor does what is said of 24 repositories that are not there.
    let absent: Vec<String> = (0..24).map(|n| format!("h/absent-{n}")).collect();
    args["scope"] = json!({"repos": absent});
    let c = core_of(held(), &["h/*"], tools_on(), small);
    refused(&c, tool, &args);
}

/// The note counts in the size of a commit page: whatever the byte budget,
/// a page takes as many rows as fit beside it, and is not refused whole
/// because the note came on top. A budget too small for one row is refused,
/// with the note.
#[test]
fn a_commit_page_leaves_room_for_the_note() {
    let [(tool, args), _] = held_commits();
    let mut served = 0;
    let mut refused = 0;
    for response_bytes in (900..3600).step_by(60) {
        let budgets = Budgets {
            response_bytes,
            ..Budgets::default()
        };
        let (v, _) = call(
            &held_core(budgets, HistoryConfig::default()),
            tool,
            args.clone(),
        );
        noted(&v);
        assert!(v.to_string().len() <= response_bytes, "{v}");
        let (rows, _) = commit_page(tool, &v);
        assert!(rows >= served, "{response_bytes}: {rows} < {served}: {v}");
        served = rows;
        refused += usize::from(rows == 0);
    }
    assert!(refused > 0);
    assert_eq!(served, 6);
}

/// Each tool of a frozen set, a call with U+FFFD in every argument that is
/// free text, and whether its answer has the note.
fn frozen_calls() -> Vec<(&'static str, Value, bool)> {
    let coordinate = "maven:org.example:gadg\u{FFFD}";
    let path = "d\u{FFFD}/a\u{FFFD}.txt";
    let query = json!({"query": "\u{FFFD}", "scope": {"path": "d\u{FFFD}/**"}});
    vec![
        ("search_code", query.clone(), true),
        ("explain_query", query, true),
        ("glob", json!({"pattern": "d\u{FFFD}/*"}), false),
        (
            "list_tree",
            json!({"repo": HELD, "path": "d\u{FFFD}"}),
            false,
        ),
        ("read_file", json!({"repo": HELD, "path": path}), false),
        (
            "list_refs",
            json!({"repo": HELD, "glob": "refs/heads/\u{FFFD}*"}),
            false,
        ),
        (
            "compare_revisions",
            json!({"repo": HELD, "base": "old", "head": "main", "path_glob": "d\u{FFFD}/*"}),
            false,
        ),
        (
            "where_else",
            json!({"target": {"snippet": "real \u{FFFD} REALMARK"}}),
            true,
        ),
        (
            "lf_deps_dependents",
            json!({"coordinate": coordinate}),
            false,
        ),
        ("lf_deps_dependencies", json!({"repo": HELD}), false),
        ("lf_deps_publishes", json!({"repo": HELD}), false),
        ("lf_deps_resolve", json!({"coordinate": coordinate}), false),
        ("lf_deps_impact", json!({"repo": HELD}), false),
        (
            "lf_deps_build_facts",
            json!({"repo": HELD, "coordinate": coordinate, "module": "\u{FFFD}"}),
            false,
        ),
        (
            "lf_deps_resolved_versions",
            json!({"coordinate": coordinate}),
            false,
        ),
        (
            "verify_claims",
            json!({"claims": [{"kind": "contains", "repo": HELD, "subject": {"query": "\u{FFFD}"}}]}),
            true,
        ),
        (
            "search_sets",
            json!({"terms": {"a": {"query": "\u{FFFD}"}}, "expr": "a"}),
            true,
        ),
    ]
}

/// The keys of every answer of a frozen set to [`frozen_calls`].
const FROZEN_KEYS: &str = "complete exact_topk generation index_lag_s order perm_as_of \
    perm_source perm_staleness_s results skipped snapshot truncation_reason";

/// A frozen set reproduces old answers, so a note added later stays out of
/// them. The notes listed in [`frozen_calls`] were there before.
#[test]
fn a_frozen_set_gets_no_new_note() {
    let graph = graph(held());
    let calls = frozen_calls();
    let mut wrong = Vec::new();
    for arm in ARMS.into_iter().filter(|a| a.is_frozen()) {
        let db = lanternfish_server::deps::DepsDb::open(&graph).unwrap();
        let toolset = Toolset::new(arm, arm.has_deps().then_some(db)).unwrap();
        let names = toolset.names();
        let c = core_of(held(), &["h/*"], toolset, Budgets::default());
        for name in names {
            let (_, args, note) = calls
                .iter()
                .find(|(n, ..)| *n == name)
                .unwrap_or_else(|| panic!("{arm} serves {name}: add a call for it"));
            let (v, _) = call(&c, name, args.clone());
            let mut want: Vec<&str> = FROZEN_KEYS.split(' ').collect();
            want.extend(note.then_some("query_note"));
            want.extend((arm == Arm::SearchRanked1 && name == "search_code").then_some("rank"));
            want.sort_unstable();
            let mut got: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
            got.sort_unstable();
            if got != want {
                wrong.push(format!("{arm} {name}: {got:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
