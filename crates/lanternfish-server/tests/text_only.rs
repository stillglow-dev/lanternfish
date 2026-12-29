//! `Lanternfish-Answer: text` on `/mcp`: an answer whose text says all of
//! it is sent without `structuredContent`; every other answer, every error
//! and every request without the header is as it was.
//!
//! The rule rests on two facts that are pinned here too: no tool of any
//! arm declares an `outputSchema` (a client then expects no structured
//! answer), and the text of each tool the rule names prints every key of
//! its JSON but the ones [`tools::TEXT_OMITS`] lists with a reason.
#[path = "support/raw_repo.rs"]
mod raw_repo;
#[path = "support/web.rs"]
mod web;

use std::collections::BTreeSet;
use std::sync::OnceLock;

use lanternfish_deps::parser::EcosystemParser;
use lanternfish_server::compare::{ChangeRow, CompareOut, RevOut};
use lanternfish_server::deps::DepsDb;
use lanternfish_server::explain::{
    AtomOut, BudgetsOut, CandidatesOut, Explanation, RankOut, ScopeOut,
};
use lanternfish_server::file_tools::{
    FileWindow, GlobRow, RefRow, RefsOut, TreeListingOut, TreeRow,
};
use lanternfish_server::http::McpHandler;
use lanternfish_server::list_repos::{RepoNote, RepoRow, ReposOut};
use lanternfish_server::meta::{
    Envelope, SkipScope, Skipped, Suggested, Truncation, TruncationReason,
};
use lanternfish_server::nav::{
    Counts, Coverage, ImportLabel, NavResults, NavRow, OutlineEntry, OutlineResults, Role, Tier,
};
use lanternfish_server::rank::{EvalVariant, Profile, RankInfo, ScoreVariant, WeightVersion};
use lanternfish_server::search_code::{ContextCut, CountRow, FileRow, MatchRow, Results};
use lanternfish_server::tools;
use lanternfish_server::toolset::{ARMS, Arm, Toolset};
use lanternfish_server::visibility::PermSource;
use lanternfish_server::where_else::{WhereMode, WhereOut, WhereRow};
use raw_repo::{PLAIN, REPO, Repo};
use serde_json::{Value, json};

// ------------------------------------------------------------ the servers

/// A file name longer than a row may show: its rows have `path_cut`.
fn long_name() -> String {
    format!("a{}.java", "p".repeat(300_000))
}

struct Fx {
    /// Keeps the repository.
    repo: Repo,
    tip: String,
    /// The default arm with the history and nav tools.
    default: web::Srv,
    /// The `full` arm, which has the `lf_deps_*` tools.
    full: web::Srv,
}

fn graph(repo: &Repo, tip: &str) -> DepsDb {
    let m = repo.manifest(tip);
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
    let db = repo.dir.path().join("deps.db");
    if !db.exists() {
        lanternfish_deps::store::write_with(&db, &corpus, &resolved, &[], None).unwrap();
    }
    DepsDb::open(&db).unwrap()
}

/// Two commits of: one file with a name too long to show, one with 2,000
/// matching lines, and two small ones.
fn fx() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| {
        let (d, mut tip) = web::cached::with_ids("repo", |d| {
            let g = Repo::new_at(d.join("r.git"));
            let commit = |version: &str, parents: &[String], n: usize| {
                let small = g.blob(&format!("class Needle {{ int {version}; }}\n"));
                let pad = "z".repeat(200);
                let many: String = (0..2_000)
                    .map(|i| format!("Needle {version} {i} {pad}\n"))
                    .collect();
                let many = g.blob(&many);
                let files = [
                    (long_name(), small.clone()),
                    ("f".to_owned(), small.clone()),
                    ("g".to_owned(), small),
                    ("lines".to_owned(), many),
                ];
                g.commit(&g.tree(&files), parents, PLAIN, "c\n", n)
            };
            let base = commit("one", &[], 1);
            vec![commit("two", std::slice::from_ref(&base), 2)]
        });
        let tip = tip.remove(0);
        let g = Repo::open(d.join("r.git"));
        let set = Toolset::default().with_history(true).unwrap();
        let default = g.core_with(&tip, set.with_nav(true).unwrap());
        let full = g.core_with(
            &tip,
            Toolset::new(Arm::Full, Some(graph(&g, &tip))).unwrap(),
        );
        Fx {
            default: web::serve(default, web::tokens(), None, |_| {}),
            full: web::serve(full, web::tokens(), None, |_| {}),
            tip,
            repo: g,
        }
    })
}

/// What `Lanternfish-Answer` a request sends.
#[derive(Clone, Copy)]
enum Header {
    None,
    Is(&'static str),
}

const TEXT: Header = Header::Is("text");

fn post(srv: &web::Srv, path: &str, header: Header, body: &Value) -> web::Resp {
    let auth = format!("Bearer {}", web::ALICE);
    let mut h = vec![
        ("Host", srv.host.as_str()),
        ("Authorization", auth.as_str()),
        ("Content-Type", "application/json"),
        ("Accept", "application/json, text/event-stream"),
        ("MCP-Protocol-Version", "2025-06-18"),
    ];
    if let Header::Is(v) = header {
        h.push(("Lanternfish-Answer", v));
    }
    let r = web::raw(&srv.addr, "POST", path, &h, body.to_string().as_bytes());
    assert_eq!(r.status, 200, "{path}: {}", r.text());
    r
}

/// The body of a `tools/call` answer.
fn mcp_body(srv: &web::Srv, header: Header, tool: &str, args: &Value) -> Vec<u8> {
    let msg = json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call",
                     "params": {"name": tool, "arguments": args}});
    post(srv, "/mcp", header, &msg).body
}

/// Its `result`.
fn mcp(srv: &web::Srv, header: Header, tool: &str, args: &Value) -> Value {
    let v: Value = serde_json::from_slice(&mcp_body(srv, header, tool, args)).unwrap();
    assert_eq!(v["id"], 7, "{v}");
    v["result"].clone()
}

fn text(result: &Value) -> &str {
    let blocks = result["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 1, "{result}");
    assert_eq!(blocks[0]["type"], "text");
    blocks[0]["text"].as_str().unwrap()
}

fn has_structured(result: &Value) -> bool {
    result.get("structuredContent").is_some()
}

/// A small search, and the same pinned to its snapshot, so that two
/// answers to it are the same bytes.
fn small_search(srv: &web::Srv) -> Value {
    let mut a = json!({"query": "Needle", "case_sensitive": true, "scope": {"path": "?"}});
    let first = mcp(srv, Header::None, "search_code", &a);
    a["snapshot"] = first["structuredContent"]["snapshot"].clone();
    a
}

/// An answer's bytes without its cursors: each call makes its own.
fn without_cursors(body: &[u8]) -> String {
    let body = std::str::from_utf8(body).unwrap();
    let mut out = String::new();
    let mut rest = body;
    while let Some(at) = rest.find("lfc1.") {
        out.push_str(&rest[..at]);
        out.push_str("<cursor>");
        let token = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
        rest = rest[at..].trim_start_matches(token);
    }
    out + rest
}

/// The header takes `structuredContent` off a plain call: the control of
/// every test of an answer that keeps it.
fn assert_rule_is_on(srv: &web::Srv) {
    let r = mcp(srv, TEXT, "search_code", &small_search(srv));
    assert!(!has_structured(&r), "the header changes nothing: {r}");
}

// ------------------------------------------------------------- the header

#[test]
fn the_header_sends_the_text_alone_and_nothing_changes_without_it() {
    let srv = &fx().default;
    let args = small_search(srv);
    let plain = mcp_body(srv, Header::None, "search_code", &args);
    let both: Value = serde_json::from_slice(&plain).unwrap();
    let both = &both["result"];
    assert_eq!(both["isError"], false);
    let rows = both["structuredContent"]["results"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{both}");
    assert_eq!(both["structuredContent"]["complete"], true);
    // Without the header the text is the tool's own and the envelope is
    // the one `/v1/tools` sends.
    let v1 = post(srv, "/v1/tools/search_code", Header::None, &args);
    let v1: Value = serde_json::from_slice(&v1.body).unwrap();
    assert_eq!(both["structuredContent"], v1);
    // (Another server over the same index: its snapshot is its own.)
    let mut unpinned = args.clone();
    unpinned.as_object_mut().unwrap().remove("snapshot");
    let own = raw_repo::output(&fx().repo.core(&fx().tip), "search_code", &unpinned);
    assert_eq!(own.structured["results"], v1["results"]);
    assert_eq!(
        text(both).rsplit_once('\n').unwrap().0,
        own.text.rsplit_once('\n').unwrap().0,
        "the text above its snapshot line"
    );

    let alone = mcp(srv, TEXT, "search_code", &args);
    assert!(!has_structured(&alone), "{alone}");
    assert_eq!(alone["isError"], false);
    assert_eq!(text(&alone), text(both));
    let mut with_envelope = alone.clone();
    with_envelope["structuredContent"] = both["structuredContent"].clone();
    assert_eq!(&with_envelope, both, "only structuredContent is gone");

    // Any other value is no header: the same bytes.
    for other in [
        "Text",
        "TEXT",
        "json",
        "both",
        "",
        " text ",
        "text, text",
        "text;q=1",
    ] {
        let body = mcp_body(srv, Header::Is(other), "search_code", &args);
        // A blank around a value is not part of it (HTTP).
        if other.trim() == "text" {
            continue;
        }
        assert_eq!(body, plain, "Lanternfish-Answer: {other:?}");
    }
    let json = serde_json::to_string(&both["structuredContent"]).unwrap();
    println!(
        "search_code, 2 files: {} bytes as JSON, {} bytes as text",
        json.len(),
        text(both).len()
    );
}

#[test]
fn a_detailed_answer_keeps_both_forms() {
    let srv = &fx().default;
    assert_rule_is_on(srv);
    let mut args = small_search(srv);
    args["response_format"] = json!("detailed");
    let plain = mcp_body(srv, Header::None, "search_code", &args);
    assert_eq!(mcp_body(srv, TEXT, "search_code", &args), plain);
    let r = mcp(srv, TEXT, "search_code", &args);
    assert!(has_structured(&r));
    let shown: Value = serde_json::from_str(text(&r)).unwrap();
    assert_eq!(shown, r["structuredContent"]);
}

#[test]
fn a_cut_text_keeps_the_structured_answer() {
    let srv = &fx().default;
    assert_rule_is_on(srv);
    let mut args = small_search(srv);
    args["scope"] = json!({"path": "lines"});
    args["lines_per_file"] = json!(100_000);
    let plain = mcp_body(srv, Header::None, "search_code", &args);
    assert_eq!(mcp_body(srv, TEXT, "search_code", &args), plain);
    let r = mcp(srv, TEXT, "search_code", &args);
    assert!(has_structured(&r), "a cut text alone");
    let t = text(&r);
    assert!(t.len() <= tools::MAX_TEXT_BYTES, "{}", t.len());
    assert!(
        t.contains("… (text truncated; structuredContent has the full answer)"),
        "the text is not cut: {} bytes",
        t.len()
    );
    // The envelope holds lines the text does not.
    let lines = r["structuredContent"]["results"][0]["lines"].as_array();
    let last = lines.unwrap().last().unwrap()[1].as_str().unwrap();
    assert!(!t.contains(last), "{last}");
}

#[test]
fn errors_and_the_other_answers_keep_both_forms() {
    let (srv, full) = (&fx().default, &fx().full);
    assert_rule_is_on(srv);
    assert_rule_is_on(full);
    let pinned = small_search(srv);
    let with = |more: Value| {
        let mut a = pinned.clone();
        for (k, v) in more.as_object().unwrap() {
            a[k] = v.clone();
        }
        a
    };
    let snapshot = &pinned["snapshot"];
    let same = |srv: &web::Srv, tool: &str, args: &Value| -> Value {
        let plain = without_cursors(&mcp_body(srv, Header::None, tool, args));
        let with = without_cursors(&mcp_body(srv, TEXT, tool, args));
        assert_eq!(with, plain, "{tool} {args}");
        let r = mcp(srv, TEXT, tool, args);
        assert!(has_structured(&r), "{tool} {args}: {r}");
        r
    };
    // An error result.
    for (tool, args) in [
        ("search_code", json!({"query": 5})),
        ("read_file", json!({"repo": REPO, "path": "no/such/file"})),
        ("list_refs", json!({"repo": "fixtures/no-such-repo"})),
    ] {
        let r = same(srv, tool, &args);
        assert_eq!(r["isError"], true, "{tool}: {r}");
        assert!(r["structuredContent"]["error"]["code"].is_string());
    }
    // A history tool, and a search over commits.
    let r = same(
        srv,
        "file_history",
        &json!({"repo": REPO, "path": "f", "snapshot": snapshot}),
    );
    assert_eq!(r["isError"], false, "{r}");
    let r = same(
        srv,
        "search_code",
        &json!({"query": "", "history": "commits", "snapshot": snapshot}),
    );
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(r["structuredContent"]["order"], "history");
    assert!(!r["structuredContent"]["results"][0]["commit"].is_null());
    // `spans: true`.
    let r = same(srv, "search_code", &with(json!({"spans": true})));
    assert!(r["structuredContent"]["results"][0]["spans"].is_array());
    let r = mcp(srv, TEXT, "search_code", &with(json!({"spans": false})));
    assert!(!has_structured(&r), "spans: false is a plain call");
    // A nav answer with a cut path; without one it is sent as text.
    let nav = json!({"symbol": "Needle", "snapshot": snapshot});
    let r = same(srv, "lf_nav_references", &nav);
    let rows = r["structuredContent"]["results"]["results"].as_array();
    assert!(rows.unwrap().iter().any(|r| r["path_cut"] == true), "{r}");
    let mut whole = nav.clone();
    whole["path"] = json!("?");
    let r = mcp(srv, TEXT, "lf_nav_references", &whole);
    assert_eq!(r["isError"], false, "{r}");
    assert!(!has_structured(&r), "no cut path: {r}");
    assert!(text(&r).contains(&format!("{REPO}@main:f:1:")), "{r}");
    // A deps tool, and a tool that is not on the list.
    let r = same(full, "lf_deps_resolve", &json!({"coordinate": "npm:lib"}));
    assert_eq!(r["isError"], false, "{r}");
    let sets = json!({"terms": {"A": {"query": "Needle"}}, "expr": "A"});
    let r = same(full, "search_sets", &sets);
    assert_eq!(r["isError"], false, "{r}");
}

#[test]
fn no_tool_of_any_arm_has_an_output_schema() {
    let f = fx();
    let mut seen = 0;
    let mut check = |what: &str, set: Toolset| {
        let core = std::sync::Arc::new(f.repo.core_with(&f.tip, set));
        let listed = serde_json::to_value(McpHandler::new(core).served_tools()).unwrap();
        for t in listed.as_array().unwrap() {
            assert!(t["name"].is_string());
            assert!(t.get("outputSchema").is_none(), "{what}: {}", t["name"]);
            seen += 1;
        }
    };
    for arm in ARMS {
        let deps = arm.has_deps().then(|| graph(&f.repo, &f.tip));
        check(arm.as_str(), Toolset::new(arm, deps).unwrap());
    }
    let default = || Toolset::new(Arm::Default, None).unwrap();
    check("default, nav", default().with_nav(true).unwrap());
    check("default, history", default().with_history(true).unwrap());
    let both = default().with_history(true).unwrap();
    check("default, nav and history", both.with_nav(true).unwrap());
    assert!(seen > 100, "{seen}");
    // Over the wire too.
    for srv in [&f.default, &f.full] {
        let msg = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
        let body = post(srv, "/mcp", TEXT, &msg).text();
        assert!(body.contains("inputSchema") && !body.contains("outputSchema"));
    }
}

#[test]
fn the_http_tools_do_not_read_the_header() {
    let srv = &fx().default;
    let args = small_search(srv);
    let plain = post(srv, "/v1/tools/search_code", Header::None, &args);
    let with = post(srv, "/v1/tools/search_code", TEXT, &args);
    assert_eq!(with.body, plain.body);
    let v: Value = serde_json::from_slice(&with.body).unwrap();
    assert_eq!(v["results"].as_array().unwrap().len(), 2);
    assert_eq!(with.header("content-type"), plain.header("content-type"));
}

// ------------------------------------------------------- what the text says

#[test]
fn a_ref_that_is_not_indexed_says_so() {
    let refs = |indexed: bool| {
        json!({"complete": true, "snapshot": "lfs1.t", "results": {"repo": "h/a", "refs": [
            {"name": "refs/heads/main", "kind": "branch", "commit": "c1", "is_default": true,
             "indexed": true},
            {"name": "refs/heads/dev", "kind": "branch", "commit": "c2", "is_default": false,
             "indexed": indexed}]}})
    };
    let args = json!({"repo": "h/a"});
    let out = tools::output_of("list_refs", &args, refs(false));
    assert!(out.text_whole);
    assert_eq!(
        out.text,
        "refs/heads/main c1 (default)\nrefs/heads/dev c2 (not indexed)\nsnapshot: lfs1.t"
    );
    let out = tools::output_of("list_refs", &args, refs(true));
    assert_eq!(
        out.text,
        "refs/heads/main c1 (default)\nrefs/heads/dev c2\nsnapshot: lfs1.t"
    );
    // The repository as the server names it, when the call named it otherwise.
    let out = tools::output_of("list_refs", &json!({"repo": "H/A"}), refs(true));
    assert!(out.text.starts_with("note: repo h/a\nrefs/heads/main c1"));
}

/// The envelope of a sample: every key an envelope can have, none at the
/// value the text leaves unsaid.
fn envelope(order: &str, results: Value) -> Value {
    json!({
        "complete": false,
        "truncation_reason": {"kind": "budget", "hint": "hint-of-the-cut", "also": ["k_limit", "cap"]},
        "exact_topk": false,
        "order": order,
        "rank": {"profile": "rank-profile", "version": "rank-version",
                 "eval": {"weights": "r1", "score": "bm25", "profile": "strict"}},
        "budget_profile": "eval",
        "generation": "generation-4411",
        "snapshot": "lfs1.snapshot-5522",
        "index_lag_s": 6633,
        "perm_as_of": "2026-01-02T03:04:05Z",
        "perm_staleness_s": 7744,
        "perm_source": "static",
        "skipped": [{"reason": "ref_not_indexed",
                     "scope": {"repo": "h/skipped-repo", "ref": "refs/heads/skipped-ref"},
                     "count": 8855, "walked_until": 1_699_990_000,
                     "suggested": {"param": "refs", "hint": "hint-of-the-entry"}}],
        "skipped_hint": "the-skipped-hint",
        "query_note": "the-query-note",
        "before": 9966,
        "cursor": "lfc1.envelope-cursor",
        "results": results,
    })
}

/// A row's place: a repository, a ref and a path.
fn at(path: &str, more: Value) -> Value {
    let mut o = json!({"repo": "h/sample", "ref": "refs/heads/main", "path": path});
    for (k, v) in more.as_object().unwrap() {
        o[k] = v.clone();
    }
    o
}

/// `(tool, arguments, answer)`: for each tool the rule names, answers that
/// together set every key the tool can send.
fn samples() -> Vec<(&'static str, Value, Value)> {
    let mut all = samples_without_import_labels();
    for (tool, _, answer) in &mut all {
        if matches!(*tool, "lf_nav_definitions" | "lf_nav_references") {
            let r = &mut answer["results"];
            r["from"] = json!("the/asked/module");
            // A name no text has, so that only a printed filter says it.
            r["imports_filter"] = json!(["the-imports-filter"]);
            r["results"][0]["import"] = json!("the-import-label");
            r["counts"]["by_import"] = json!({"imported": 1308, "in_module": 1309,
                                              "not_imported": 1310, "unknown": 1311});
        }
    }
    all
}

/// [`samples`] without what a call with `from` adds, which no frozen arm
/// can answer: the frozen arms' text is pinned over these.
fn samples_without_import_labels() -> Vec<(&'static str, Value, Value)> {
    let nav_row = |more: Value| {
        at(
            "src/nav.go",
            json!({"path_cut": true, "line": 1201, "col_start": 1202, "col_end": 1203,
                   "line_text": "the-nav-line", "line_cut": true, "text_lossy": true,
                   "tier": "syntactic", "role": "definition", "grammar": "go"}),
        )
        .as_object()
        .unwrap()
        .iter()
        .chain(more.as_object().unwrap())
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect::<serde_json::Map<_, _>>()
    };
    let nav = json!({
        "symbol": "NavSymbol", "tool_order": "role", "roles_filter": ["definition"],
        "tiers_ran": ["syntactic", "search"], "nav": "available",
        "results": [nav_row(json!({"kind": "function"})),
                    nav_row(json!({"role": "unparsed", "tier": "search", "reason": "no_grammar"}))],
        "counts": {"rows": 1301, "selected": 1302, "returned": 2, "before": 1303,
                   "by_role": {"definition": 1304, "unparsed": 1305},
                   "by_tier": {"syntactic": 1306, "search": 1307}},
        "coverage": {"files": 1401, "files_syntactic": 1402, "files_search": {"no_grammar": 1403}},
        "scope_notes": {"edges_out_of_scope": 1501},
        "cursor": "lfc1.nav-cursor",
    });
    let none = json!({});
    let mut all = vec![
        (
            "search_code",
            none.clone(),
            envelope(
                "rank",
                json!([at(
                    "src/match.go",
                    json!({
                "path_cut": true, "indexed_commit": "c0ffee01", "match_count": 4101,
                "lines": [[4102, "the-matching-line"]], "lines_omitted": 4103, "cut_lines": 4104,
                "context": [[4100, "the-context-line"]], "context_cut_lines": 4105,
                "context_cut": "response_size", "category": "test",
                "spans": [[[4, 12]]], "text_lossy": true})
                )]),
            ),
        ),
        (
            "search_code",
            json!({"mode": "files"}),
            envelope(
                "rank",
                json!([at(
                    "src/file.go",
                    json!({
                "path_cut": true, "indexed_commit": "c0ffee02", "match_count": 4201,
                "category": "test"})
                )]),
            ),
        ),
        (
            "search_code",
            json!({"mode": "repo_counts"}),
            envelope(
                "rank",
                json!([{"repo": "h/sample", "ref": "refs/heads/main",
                "indexed_commit": "c0ffee03", "match_count": 4301, "file_count": 4302,
                "exact": false}]),
            ),
        ),
        (
            "glob",
            none.clone(),
            envelope(
                "rank",
                json!([
                    at(
                        "bin/link",
                        json!({"path_cut": true, "indexed_commit": "c0ffee04",
                    "kind": "symlink", "searchable": false, "reason": "symlink"})
                    ),
                    at(
                        "vendor/mod",
                        json!({"indexed_commit": "c0ffee05", "kind": "submodule",
                    "searchable": false})
                    )
                ]),
            ),
        ),
        (
            "list_tree",
            none.clone(),
            envelope(
                "rank",
                at(
                    "the-dir",
                    json!({"indexed_commit": "c0ffee06", "entries": [
                {"path": "the-dir/sub", "kind": "dir"},
                {"path": "the-dir/link", "path_cut": true, "kind": "symlink", "size": 5101,
                 "searchable": false, "reason": "symlink"}],
                "before": 5102, "cursor": "lfc1.tree-cursor"}),
                ),
            ),
        ),
        (
            "read_file",
            none.clone(),
            envelope(
                "rank",
                at(
                    "src/read.go",
                    json!({"indexed_commit": "c0ffee07", "size": 6101,
                "total_lines": 6102, "offset": 6103, "lines": [[6103, "the-file-line"]],
                "next_offset": 6104, "cut_lines": 6105, "text_lossy": true}),
                ),
            ),
        ),
        (
            "list_refs",
            json!({"repo": "H/Sample"}),
            envelope(
                "rank",
                json!({"repo": "h/sample", "contains_commit": "c0ffee08", "refs": [
                {"name": "refs/tags/v1", "kind": "tag", "commit": "c0ffee09", "is_default": true,
                 "indexed": false}]}),
            ),
        ),
        (
            "list_repos",
            none.clone(),
            envelope(
                "rank",
                json!({"next_after": "h/listed", "repos": [
                {"repo": "h/listed", "host": "h", "default_ref": "refs/heads/trunk",
                 "state": "held", "notes": [{"reason": "ref_stale", "ref": "refs/heads/dev",
                                             "hint": "hint-of-the-note"}]}]}),
            ),
        ),
        (
            "compare_revisions",
            none.clone(),
            envelope(
                "rank",
                json!({"repo": "h/sample", "change_count": 7101,
                "base": {"commit": "c0ffee0a", "ref": "refs/tags/v1"},
                "head": {"commit": "c0ffee0b", "ref": "refs/heads/main"},
                "cursor": "lfc1.compare-cursor",
                "changes": [
                    {"path": "bin/run", "path_cut": true, "status": "type_changed",
                     "kind": "symlink", "old_mode": "100644", "new_mode": "120000",
                     "old_blob": "b10b0001", "new_blob": "b10b0002", "patch": null,
                     "reason": "symlink"},
                    {"path": "src/changed.go", "status": "modified", "kind": "submodule",
                     "old_mode": "100644", "new_mode": "160000", "old_blob": "b10b0003",
                     "new_blob": "b10b0004", "patch": "@@ -1 +1 @@\n-the-old-line\n+the-new-line\n",
                     "cut_lines": 7102, "cut_line_bytes": 7103, "text_lossy": true},
                    // Added and deleted: one mode each, neither a plain file's.
                    {"path": "bin/added", "status": "added", "kind": "file",
                     "old_mode": null, "new_mode": "100755", "old_blob": null,
                     "new_blob": "b10b0006"},
                    {"path": "bin/deleted", "status": "deleted", "kind": "file",
                     "old_mode": "100775", "new_mode": null, "old_blob": "b10b0007",
                     "new_blob": null}]}),
            ),
        ),
        (
            "where_else",
            none.clone(),
            envelope(
                "rank",
                json!({"mode": "near", "blob": "b10b0005", "occurrence_count": 8101,
                "occurrences": [at("src/copy.go", json!({"path_cut": true,
                    "indexed_commit": "c0ffee0c", "line": 8102, "kind": "symlink",
                    "searchable": false, "match": "near", "matched": 8103, "of": 8104}))]}),
            ),
        ),
        (
            "explain_query",
            none.clone(),
            envelope(
                "rank",
                json!({"syntax": "pattern", "mode": "matches", "k": 9101,
                "class": "interactive",
                "atoms": [{"pattern": "the-pattern", "regex": true, "case_sensitive": true,
                           "effective_regex": "the-regex", "positive": false, "grams": 9102,
                           "full_scan": true}],
                "scope": {"ref_count": 9103, "refs": ["h/sample@refs/heads/main"]},
                "budgets": {"candidate_bytes": 9104, "verify_bytes": 9105, "response_bytes": 9106},
                "candidates": {"docs": 9107, "bytes": 9108},
                "rank": {"profile": "the-profile", "version": "the-version", "d_max": 9109,
                         "weights": {"a-weight": 9110}},
                "warnings": ["the-warning"]}),
            ),
        ),
        (
            "lf_nav_definitions",
            none.clone(),
            envelope("nav_role", nav.clone()),
        ),
        ("lf_nav_references", none.clone(), envelope("nav_role", nav)),
        (
            "lf_nav_outline",
            none,
            envelope(
                "nav_role",
                at(
                    "src/outline.go",
                    json!({"indexed_commit": "c0ffee0d",
                "nav": "available", "grammar": "go", "status": "parsed",
                "in_error_regions": 1601, "parse_errors": true, "total": 1605, "before": 1606,
                "cursor": "lfc1.outline-cursor",
                "symbols": [{"name": "OutlineSymbol", "kind": "function", "line": 1602,
                             "col_start": 1603, "col_end": 1604, "name_cut": true}]}),
                ),
            ),
        ),
    ];
    // Only `search_code`, whose results are a list, pages in its envelope.
    for (tool, _, answer) in &mut all {
        if *tool != "search_code" {
            let envelope = answer.as_object_mut().unwrap();
            envelope.remove("before");
            envelope.remove("cursor");
        }
    }
    all
}

/// The samples of the lean arm's tools, as its agents' answers are: the two
/// tools with grouped rows say how many repositories the call was over, and
/// `glob` pages in its envelope as `search_code` does.
fn lean_samples() -> Vec<(&'static str, Value, Value)> {
    let listed = Toolset::new(Arm::Lean, None).unwrap();
    let listed = listed.with_nav(true).unwrap().names();
    let mut all = samples();
    all.retain(|(tool, ..)| listed.contains(tool));
    for (tool, _, answer) in &mut all {
        if GROUPED.contains(tool) {
            answer["scope_repos"] = json!(3377);
            answer["before"] = json!(9966);
            answer["cursor"] = json!("lfc1.envelope-cursor");
        }
    }
    all
}

/// The tools with grouped rows.
const GROUPED: [&str; 2] = ["search_code", "glob"];

/// Every value of `v` with the path of its key: `a.b`, and `[]` for the
/// rows of a list.
fn leaves(v: &Value, path: &str, out: &mut Vec<(String, Value)>) {
    match v {
        Value::Object(o) => {
            for (k, x) in o {
                let p = if path.is_empty() {
                    k.clone()
                } else {
                    format!("{path}.{k}")
                };
                leaves(x, &p, out);
            }
        }
        Value::Array(a) => {
            for x in a {
                leaves(x, &format!("{path}[]"), out);
            }
        }
        x => out.push((path.to_owned(), x.clone())),
    }
}

/// The reason [`tools::TEXT_OMITS`] gives for leaving `path` of `tool`'s
/// answer out of the text: the key itself, or one above it.
fn omitted(tool: &str, path: &str) -> Option<&'static str> {
    let under = |key: &str| {
        path == key
            || path
                .strip_prefix(key)
                .is_some_and(|rest| rest.starts_with(['.', '[']))
    };
    tools::TEXT_OMITS
        .iter()
        .filter(|(t, _)| *t == "*" || *t == tool)
        .flat_map(|(_, keys)| keys.iter())
        .find(|(key, _)| under(key))
        .map(|(_, why)| *why)
}

/// What the text says for a flag or a word that it does not print as it is.
const SAID: &[(&str, &str, &str)] = &[
    ("complete", "false", "complete: false ("),
    ("order", "\"rank\"", "note: order rank"),
    ("path_cut", "true", "path cut"),
    ("text_lossy", "true", "U+FFFD"),
    ("exact", "false", "(lower bound)"),
    ("searchable", "false", "not searchable"),
    ("is_default", "true", " (default)"),
    ("indexed", "false", " (not indexed)"),
    ("line_cut", "true", " …"),
    ("parse_errors", "true", "the parse found errors"),
    ("name_cut", "true", " (name not exact)"),
    ("kind", "\"dir\"", "the-dir/sub/"),
];

/// Keys that are neither printed nor in [`tools::TEXT_OMITS`], with the
/// reason: each is listed in the hand-back of this change.
const NOT_IN_THE_TABLE: &[(&str, &str, &str)] = &[
    // The nav tools have one order, and their text is in it.
    ("lf_nav_", "order", "always nav_role on these tools"),
];

/// Whether the text of `tool` says the value at `path`.
fn says(tool: &str, text: &str, path: &str, value: &Value) -> bool {
    let key = path
        .trim_end_matches("[]")
        .rsplit('.')
        .next()
        .unwrap()
        .trim_end_matches("[]");
    let word = |w: &str| {
        text.match_indices(w).any(|(at, _)| {
            let digit = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric());
            !digit(text[..at].chars().next_back()) && !digit(text[at + w.len()..].chars().next())
        })
    };
    // `explain_query` is shown as JSON: the key and the value as written.
    if tool == "explain_query" && path.starts_with("results.") {
        return text.contains(&format!("\"{key}\": {value}"))
            || (text.contains(&format!("\"{key}\": [")) && text.contains(&value.to_string()));
    }
    let written = value.to_string();
    if let Some((_, _, said)) = SAID.iter().find(|(k, v, _)| *k == key && *v == written) {
        return text.contains(said);
    }
    match value {
        Value::String(s) => {
            let short = s.strip_prefix("refs/heads/").unwrap_or(s);
            let nav = tool.starts_with("lf_nav_") && path.starts_with("results.");
            s.lines().all(|l| text.contains(l)) || (nav && word(short))
        }
        // A column is shown as editors count it, from 1.
        Value::Number(n) if key == "col_start" => word(&(n.as_u64().unwrap() + 1).to_string()),
        // The rows before a page: the page says where its own begin.
        Value::Number(n) if key == "before" => {
            word(&(n.as_u64().unwrap() + 1).to_string()) || word(&n.to_string())
        }
        Value::Number(n) => word(&n.to_string()),
        Value::Bool(_) | Value::Null => false,
        Value::Array(_) | Value::Object(_) => unreachable!(),
    }
}

/// Checks that the text `arm`'s agents get of each of `samples` says every
/// key or [`tools::TEXT_OMITS`] names it. The keys the table names, by tool,
/// and the tools.
fn every_key_is_said(
    arm: Arm,
    samples: Vec<(&'static str, Value, Value)>,
) -> (BTreeSet<(&'static str, String)>, BTreeSet<&'static str>) {
    let mut named = BTreeSet::new();
    let mut tools_seen = BTreeSet::new();
    for (tool, args, answer) in samples {
        tools_seen.insert(tool);
        let out = tools::output_on(arm, tool, &args, answer.clone());
        assert!(out.text_whole, "{tool}");
        let mut all = Vec::new();
        leaves(&answer, "", &mut all);
        let mut missing = Vec::new();
        for (path, value) in &all {
            if let Some(why) = omitted(tool, path) {
                assert!(!why.is_empty(), "{tool}: {path} has no reason");
                named.insert((tool, path.clone()));
                continue;
            }
            let known = NOT_IN_THE_TABLE
                .iter()
                .any(|(t, p, _)| tool.starts_with(t) && path == p);
            // `patch: null` is said by the row's reason.
            let no_patch = path.ends_with(".patch") && value.is_null();
            // The side that an added or a deleted file does not have: the
            // status says it.
            let no_side = path.ends_with("_mode") && value.is_null();
            // A row that names no kind is a file.
            let plain = path.ends_with("changes[].kind") && value == "file";
            if known || no_patch || no_side || plain {
                continue;
            }
            // The grouped text has a verdict for `complete`, and a branch
            // of a row or of a `skipped[]` entry without its `refs/`.
            let grouped = arm.is_lean()
                && match path.as_str() {
                    "complete" => out.text.contains("\nanswer: incomplete ("),
                    "results[].ref" | "skipped[].scope.ref" => {
                        let short = value.as_str().unwrap().strip_prefix("refs/").unwrap();
                        out.text.contains(&format!("@{short} "))
                    }
                    _ => false,
                };
            if !grouped && !says(tool, &out.text, path, value) {
                missing.push(format!("{path} = {value}"));
            }
        }
        assert!(
            missing.is_empty(),
            "{tool} {args}: neither in the text nor in TEXT_OMITS: {missing:#?}\n{}",
            out.text
        );
    }
    (named, tools_seen)
}

/// The grouped text of the lean arm says as much: an answer of it is sent
/// as text alone by the same rule.
#[test]
fn the_grouped_text_says_every_key_or_the_table_names_it() {
    let (_, tools_seen) = every_key_is_said(Arm::Lean, lean_samples());
    let lean = Toolset::new(Arm::Lean, None).unwrap();
    let lean = lean.with_nav(true).unwrap();
    assert_eq!(tools_seen, lean.names().into_iter().collect());
    for (tool, args, answer) in lean_samples() {
        let out = tools::output_on(Arm::Lean, tool, &args, answer);
        assert!(
            out.text
                .contains("\nanswer: incomplete (budget + k_limit + cap)")
        );
        let spans = json!({"spans": true});
        let sent = |args: &Value| tools::text_alone(tools::AnswerForm::Text, tool, args, &out);
        // (A nav answer with a cut path is never sent alone.)
        assert_eq!(sent(&args), !tool.starts_with("lf_nav_"), "{tool}");
        assert!(!sent(&spans), "{tool}");
    }
}

#[test]
fn the_text_says_every_key_or_the_table_names_it() {
    let (named, tools_seen) = every_key_is_said(Arm::Default, samples());
    let listed: BTreeSet<&str> = tools::TEXT_ALONE_TOOLS.into_iter().collect();
    assert_eq!(tools_seen, listed, "a sample for each tool of the rule");
    // The table names no key that no sample has, and only these tools.
    for (tool, keys) in tools::TEXT_OMITS {
        assert!(*tool == "*" || listed.contains(tool), "{tool}");
        for (key, _) in *keys {
            let used = |t: &&str| {
                let under = |p: &String| {
                    let rest = p.strip_prefix(key);
                    rest.is_some_and(|r| r.is_empty() || r.starts_with(['.', '[']))
                };
                named.iter().any(|(n, p)| *n == *t && under(p))
            };
            match *tool {
                "*" => assert!(listed.iter().all(&used), "{key}"),
                t => assert!(used(&t), "{t}: {key} is in no sample"),
            }
        }
    }
}

/// Keys that hold names of the answer's own: counts by role or reason.
const OPEN: [&str; 5] = [
    "by_role",
    "by_tier",
    "files_search",
    "scope_notes",
    "weights",
];

/// The envelope of `tool` as the server builds it, with every field set.
/// Each struct here and in [`built`] is written field by field, with no
/// `..`: a field added to one of them does not compile until it is set
/// here, and then [`the_samples_set_every_field_of_the_answer_structs`]
/// fails until a sample sets it too.
fn enveloped<T: serde::Serialize>(tool: &'static str, results: T) -> (&'static str, Value) {
    let eval = EvalVariant {
        weights: Some(WeightVersion::R1),
        score: ScoreVariant::Bm25,
        profile: Some(Profile::Strict),
    };
    let skipped = Skipped {
        reason: "ref_not_indexed",
        scope: SkipScope {
            repo: Some("h/r".into()),
            ref_name: Some("refs/heads/main".into()),
        },
        count: Some(1),
        walked_until: Some(1),
        suggested: Suggested {
            param: "refs",
            hint: "h".into(),
        },
    };
    let envelope = Envelope {
        complete: false,
        truncation_reason: Some(TruncationReason {
            kind: Truncation::Budget,
            hint: Some("h".into()),
            also: vec![Truncation::Cap],
        }),
        exact_topk: false,
        order: "rank",
        rank: Some(RankInfo {
            profile: Profile::Strict,
            version: "v",
            eval: Some(eval),
        }),
        budget_profile: Some("eval"),
        generation: "g".into(),
        snapshot: "s".into(),
        index_lag_s: Some(1),
        perm_as_of: "t".into(),
        perm_staleness_s: 1,
        perm_source: PermSource::Static,
        skipped: vec![skipped],
        skipped_hint: Some("h".into()),
        query_note: Some("n"),
        scope_repos: Some(1),
        before: Some(1),
        cursor: Some("c".into()),
        results,
    };
    let mut v = serde_json::to_value(envelope).unwrap();
    // Only the tools with grouped rows page in their envelope and count the
    // repositories in scope (`glob` on the lean arm), as in `lean_samples`.
    if !GROUPED.contains(&tool) {
        let envelope = v.as_object_mut().unwrap();
        envelope.remove("scope_repos");
        envelope.remove("before");
        envelope.remove("cursor");
    }
    (tool, v)
}

/// An answer of each tool of the rule (of each mode of `search_code`),
/// every field of every struct in it set to a value that is sent.
fn built() -> Vec<(&'static str, Value)> {
    let s = |t: &str| t.to_owned();
    let nav = || NavResults {
        symbol: s("S"),
        tool_order: "role",
        roles_filter: Some(vec![Role::Definition]),
        from: Some(s("m")),
        imports_filter: Some(vec![ImportLabel::Imported]),
        tiers_ran: vec![Tier::Syntactic],
        nav: "available",
        results: vec![NavRow {
            repo: s("h/r"),
            ref_name: s("refs/heads/main"),
            path: s("p"),
            path_cut: true,
            line: 1,
            col_start: 1,
            col_end: 2,
            line_text: s("t"),
            line_cut: true,
            text_lossy: true,
            tier: Tier::Syntactic,
            role: Role::Definition,
            kind: Some("function"),
            reason: Some("no_grammar"),
            grammar: Some("go"),
            import: Some(ImportLabel::Imported),
        }],
        counts: Counts {
            rows: 1,
            selected: 1,
            returned: 1,
            before: Some(1),
            by_role: [("definition", 1)].into(),
            by_tier: [("syntactic", 1)].into(),
            by_import: Some([("imported", 1)].into()),
        },
        coverage: Coverage {
            files: 1,
            files_syntactic: 1,
            files_search: [("no_grammar", 1)].into(),
        },
        scope_notes: Some([("edges_out_of_scope", 1)].into()),
        cursor: Some(s("c")),
    };
    vec![
        enveloped(
            "search_code",
            Results::Matches(vec![MatchRow {
                repo: s("h/r"),
                ref_name: s("refs/heads/main"),
                path: s("p"),
                path_cut: true,
                whole_path: Some("p".into()),
                indexed_commit: s("c"),
                match_count: 1,
                lines: vec![(1, s("l"))],
                lines_omitted: 1,
                cut_lines: 1,
                context: vec![(2, s("c"))],
                context_cut_lines: 1,
                context_cut: Some(ContextCut::ResponseSize),
                category: Some("test"),
                spans: Some(vec![vec![(0, 1)]]),
                text_lossy: true,
            }]),
        ),
        enveloped(
            "search_code",
            Results::Files(vec![FileRow {
                repo: s("h/r"),
                ref_name: s("refs/heads/main"),
                path: s("p"),
                path_cut: true,
                whole_path: Some("p".into()),
                indexed_commit: s("c"),
                match_count: 1,
                category: Some("test"),
            }]),
        ),
        enveloped(
            "search_code",
            Results::RepoCounts(vec![CountRow {
                repo: s("h/r"),
                ref_name: s("refs/heads/main"),
                indexed_commit: s("c"),
                match_count: 1,
                file_count: 1,
                exact: false,
            }]),
        ),
        enveloped(
            "glob",
            vec![GlobRow {
                repo: s("h/r"),
                ref_name: s("refs/heads/main"),
                path: s("p"),
                path_cut: true,
                indexed_commit: s("c"),
                kind: "symlink",
                searchable: false,
                reason: Some("symlink"),
            }],
        ),
        enveloped(
            "list_tree",
            TreeListingOut {
                repo: s("h/r"),
                ref_name: s("refs/heads/main"),
                indexed_commit: s("c"),
                path: s("d"),
                entries: vec![TreeRow {
                    path: s("d/p"),
                    path_cut: true,
                    kind: "symlink",
                    size: Some(1),
                    searchable: Some(false),
                    reason: Some("symlink"),
                }],
                before: Some(1),
                cursor: Some(s("c")),
            },
        ),
        enveloped(
            "read_file",
            FileWindow {
                repo: s("h/r"),
                ref_name: s("refs/heads/main"),
                path: s("p"),
                indexed_commit: s("c"),
                size: 1,
                total_lines: 1,
                offset: 1,
                lines: vec![(1, s("l"))],
                next_offset: Some(2),
                cut_lines: 1,
                text_lossy: true,
            },
        ),
        enveloped(
            "list_refs",
            RefsOut {
                repo: s("h/r"),
                contains_commit: Some(s("c")),
                refs: vec![RefRow {
                    name: s("refs/heads/main"),
                    kind: "branch",
                    commit: s("c"),
                    is_default: true,
                    indexed: false,
                }],
            },
        ),
        enveloped(
            "list_repos",
            ReposOut {
                repos: vec![RepoRow {
                    repo: s("h/r"),
                    host: Some(s("h")),
                    default_ref: Some(s("refs/heads/main")),
                    state: "held",
                    notes: vec![RepoNote {
                        reason: "ref_stale",
                        ref_name: Some(s("refs/heads/dev")),
                        hint: s("h"),
                    }],
                }],
                next_after: Some(s("h/r")),
            },
        ),
        enveloped(
            "compare_revisions",
            CompareOut {
                repo: s("h/r"),
                base: RevOut {
                    commit: s("c"),
                    ref_name: Some(s("refs/tags/v1")),
                },
                head: RevOut {
                    commit: s("c"),
                    ref_name: Some(s("refs/heads/main")),
                },
                change_count: 1,
                changes: vec![ChangeRow {
                    path: s("p"),
                    path_cut: true,
                    status: "modified",
                    kind: "file",
                    old_mode: Some(s("100644")),
                    new_mode: Some(s("100755")),
                    old_blob: Some(s("b")),
                    new_blob: Some(s("b")),
                    patch: Some(Some(s("@@"))),
                    reason: Some("binary"),
                    cut_lines: 1,
                    cut_line_bytes: 1,
                    text_lossy: true,
                }],
                cursor: Some(s("c")),
            },
        ),
        enveloped(
            "where_else",
            WhereOut {
                mode: WhereMode::Near,
                blob: Some(s("b")),
                occurrence_count: 1,
                occurrences: vec![WhereRow {
                    repo: s("h/r"),
                    ref_name: s("refs/heads/main"),
                    path: s("p"),
                    path_cut: true,
                    indexed_commit: s("c"),
                    line: Some(1),
                    kind: Some("symlink"),
                    searchable: Some(false),
                    match_kind: WhereMode::Near,
                    matched: Some(1),
                    of: Some(1),
                }],
            },
        ),
        enveloped(
            "explain_query",
            Explanation {
                syntax: "pattern",
                mode: "matches",
                k: Some(1),
                class: "interactive",
                atoms: vec![AtomOut {
                    pattern: s("p"),
                    regex: true,
                    case_sensitive: true,
                    effective_regex: s("p"),
                    positive: false,
                    grams: Some(1),
                    full_scan: Some(true),
                }],
                scope: ScopeOut {
                    ref_count: 1,
                    refs: vec![s("h/r@refs/heads/main")],
                },
                budgets: Some(BudgetsOut {
                    candidate_bytes: 1,
                    verify_bytes: 1,
                    response_bytes: 1,
                }),
                candidates: Some(CandidatesOut { docs: 1, bytes: 1 }),
                rank: Some(RankOut {
                    profile: Profile::Strict,
                    version: "v",
                    d_max: 1,
                    weights: lanternfish_server::rank::R2,
                }),
                warnings: vec![s("w")],
            },
        ),
        enveloped("lf_nav_definitions", nav()),
        enveloped("lf_nav_references", nav()),
        enveloped(
            "lf_nav_outline",
            OutlineResults {
                repo: s("h/r"),
                ref_name: s("refs/heads/main"),
                path: s("p"),
                indexed_commit: s("c"),
                nav: "available",
                grammar: Some("go"),
                status: "parsed",
                in_error_regions: 1,
                parse_errors: true,
                symbols: vec![OutlineEntry {
                    name: s("S"),
                    kind: "function",
                    line: 1,
                    col_start: 1,
                    col_end: 2,
                    name_cut: true,
                }],
                total: 1,
                before: Some(1),
                cursor: Some(s("c")),
            },
        ),
    ]
}

/// The paths of the keys the samples of `tool` set.
fn sample_keys(tool: &str) -> BTreeSet<String> {
    let mut have = BTreeSet::new();
    for (t, _, answer) in samples().into_iter().chain(lean_samples()) {
        if t == tool {
            let mut all = Vec::new();
            leaves(&answer, "", &mut all);
            have.extend(all.into_iter().map(|(p, _)| p));
        }
    }
    have
}

/// A field that a sample never sets would slip past the check of the text:
/// every field of every struct an answer of these tools is serialised from
/// is a key of the tool's samples.
#[test]
fn the_samples_set_every_field_of_the_answer_structs() {
    let mut tools_built = BTreeSet::new();
    for (tool, answer) in built() {
        tools_built.insert(tool);
        let have = sample_keys(tool);
        let mut all = Vec::new();
        leaves(&answer, "", &mut all);
        assert!(all.len() > 20, "{tool}: {answer}");
        for (path, value) in all {
            assert!(!value.is_null(), "{tool}: {path} is not set");
            let named = OPEN.iter().any(|k| path.contains(&format!(".{k}.")));
            assert!(
                have.contains(&path) || named,
                "{tool}: no sample sets {path}"
            );
        }
    }
    let listed: BTreeSet<&str> = tools::TEXT_ALONE_TOOLS.into_iter().collect();
    assert_eq!(
        tools_built, listed,
        "an answer built for each tool of the rule"
    );
}

/// The samples are not short of a key: every key of a real answer of each
/// tool is a key of its samples.
#[test]
fn the_samples_have_every_key_of_a_real_answer() {
    let srv = &fx().default;
    let snapshot = small_search(srv)["snapshot"].clone();
    let search = |more: Value| {
        let mut a = json!({"query": "Needle"});
        for (k, v) in more.as_object().unwrap() {
            a[k] = v.clone();
        }
        a
    };
    let file = json!({"repo": REPO, "path": "f"});
    let calls = [
        (
            "search_code",
            search(json!({"order": "rank", "k": 2, "context": 1})),
        ),
        ("search_code", search(json!({"mode": "files"}))),
        ("search_code", search(json!({"mode": "repo_counts"}))),
        ("glob", json!({"pattern": "*"})),
        ("list_tree", json!({"repo": REPO})),
        (
            "read_file",
            json!({"repo": REPO, "path": "lines", "limit": 3}),
        ),
        ("list_refs", json!({"repo": REPO})),
        ("list_repos", json!({})),
        (
            "compare_revisions",
            json!({"repo": REPO, "base": "main~1", "head": "main", "patch": true}),
        ),
        ("where_else", json!({"target": {"file": file}})),
        ("explain_query", search(json!({}))),
        ("lf_nav_definitions", json!({"symbol": "Needle"})),
        ("lf_nav_references", json!({"symbol": "Needle"})),
        ("lf_nav_outline", file.clone()),
    ];
    let open = OPEN;
    for (tool, mut args) in calls {
        if tool != "compare_revisions" {
            args["snapshot"] = snapshot.clone();
        } else {
            args["base"] = json!(
                raw_repo::answer(
                    &fx().repo.core(&fx().tip),
                    "list_commits",
                    &json!({"repo": REPO})
                )["results"]["commits"][1]["commit"]
            );
        }
        let r = mcp(srv, Header::None, tool, &args);
        assert_eq!(r["isError"], false, "{tool} {args}: {r}");
        let mut real = Vec::new();
        leaves(&r["structuredContent"], "", &mut real);
        let have = sample_keys(tool);
        for (path, value) in real {
            let below = |p: &String| {
                p.starts_with(&format!("{path}.")) || p.starts_with(&format!("{path}["))
            };
            let named = open.iter().any(|k| path.contains(&format!(".{k}.")));
            // An absent value (`null`) of a key the samples set.
            let unset = value.is_null() && have.iter().any(below);
            assert!(
                have.contains(&path) || named || unset,
                "{tool}: the samples have no {path} (= {value})"
            );
        }
    }
}

// --------------------------------------------------------- the frozen arms

/// What the text has said since it may be sent alone: `(what, the tool or
/// "" for every tool, the words)`. A frozen arm's text has none of them.
const ADDITIONS: &[(&str, &str, &str)] = &[
    ("a cut path, on a row", "", " [path cut]"),
    (
        "a cut path, under matching lines",
        "search_code",
        "… path cut",
    ),
    ("the commit of a listing", "list_tree", " (commit "),
    (
        "the size and commit of a file",
        "read_file",
        " bytes, commit ",
    ),
    ("the kind of a row", "glob", " [symlink]"),
    ("the kind of an entry", "list_tree", " [symlink]"),
    ("not searchable, no reason", "glob", " [not searchable]"),
    ("the repository of a listing", "list_refs", "note: repo "),
    ("a ref that is not indexed", "list_refs", " (not indexed)"),
    ("the hint of a note", "list_repos", " (hint-of-the-note)"),
    ("the count of occurrences", "where_else", " occurrences, "),
    (
        "a change of mode",
        "compare_revisions",
        " [mode 100644 -> 120000]",
    ),
    (
        "the mode of an added file",
        "compare_revisions",
        " [mode 100755]",
    ),
    ("how far a walk came", "", " walked_until "),
    (
        "the age of the permissions",
        "",
        "permissions were last confirmed",
    ),
    ("the order", "", "note: order rank"),
];

fn frozen_arms() -> Vec<Arm> {
    let frozen: Vec<Arm> = ARMS
        .into_iter()
        .filter(|a| a.frozen_copy().is_some())
        .collect();
    assert_eq!(frozen.len(), 8);
    frozen
}

/// The text of each sample as the renderer of the commit before the
/// additions gave it (38e11c5: its `text_of` over these samples, written
/// out as JSON, in a unit test added there for the purpose), by a digest
/// over `(tool, arguments, text)` in the order of
/// [`samples_without_import_labels`].
const SAMPLES_AS_THEY_WERE: &str =
    "147ccebae4faf438545b0cb3fdda5ae2ac9fa3e8407b25c0f5751d8119e052db";

/// Each frozen arm, over answers that hold what brings out every one of
/// the additions (the default arm's text of the same answers says each):
/// its text says none of them, and is the text of the commit before them.
#[test]
fn a_frozen_arm_says_none_of_what_the_text_has_said_since() {
    let mut brought_out = BTreeSet::new();
    let mut all = blake3::Hasher::new();
    for (tool, args, answer) in samples_without_import_labels() {
        let live = tools::output_of(tool, &args, answer.clone()).text;
        let applies = |of: &str| of.is_empty() || of == tool;
        for (what, of, words) in ADDITIONS {
            if applies(of) && live.contains(words) {
                brought_out.insert(*what);
            }
        }
        let mut texts = BTreeSet::new();
        for arm in frozen_arms() {
            let out = tools::output_on(arm, tool, &args, answer.clone());
            for (what, of, words) in ADDITIONS {
                assert!(
                    !(applies(of) && out.text.contains(words)),
                    "{arm} {tool}: the text says {what} ({words:?}):\n{}",
                    out.text
                );
            }
            texts.insert(out.text);
        }
        assert_eq!(texts.len(), 1, "{tool}: the frozen arms differ");
        let text = texts.pop_first().unwrap();
        for part in [
            tool.as_bytes(),
            args.to_string().as_bytes(),
            text.as_bytes(),
        ] {
            all.update(&(part.len() as u64).to_le_bytes());
            all.update(part);
        }
        // A live evaluation arm is no frozen copy: it says what the
        // default arm says.
        let search = tools::output_on(Arm::Search, tool, &args, answer.clone());
        for (_, of, words) in ADDITIONS {
            if applies(of) {
                assert_eq!(search.text.contains(words), live.contains(words), "{tool}");
            }
        }
    }
    let all_of_them: BTreeSet<&str> = ADDITIONS.iter().map(|a| a.0).collect();
    assert_eq!(brought_out, all_of_them, "the samples bring out each");
    assert_eq!(
        all.finalize().to_hex().as_str(),
        SAMPLES_AS_THEY_WERE,
        "a frozen arm's text of the samples is not the one it had"
    );
}

/// A frozen arm's text lacks what the rule of the header rests on, so the
/// header takes nothing off its answers: they are sent in both forms, byte
/// for byte as without it. A live evaluation arm keeps the rule.
#[test]
fn the_header_takes_nothing_off_a_frozen_arms_answer() {
    use tools::AnswerForm;
    let f = fx();
    for arm in ARMS {
        let asked = AnswerForm::Text.on(arm);
        let kept = if arm.frozen_copy().is_some() {
            AnswerForm::Both
        } else {
            AnswerForm::Text
        };
        assert_eq!(asked, kept, "{arm}");
        assert_eq!(AnswerForm::Both.on(arm), AnswerForm::Both, "{arm}");
    }
    let serve = |arm: Arm| {
        let core = f.repo.core_with(&f.tip, Toolset::new(arm, None).unwrap());
        web::serve(core, web::tokens(), None, |_| {})
    };
    let calls = [
        (
            "search_code",
            json!({"query": "Needle", "scope": {"path": "?"}}),
        ),
        ("glob", json!({"pattern": "?"})),
        ("list_tree", json!({"repo": REPO})),
        ("read_file", json!({"repo": REPO, "path": "f"})),
        ("list_refs", json!({"repo": REPO})),
    ];
    // The control: on the default arm, and on a live evaluation arm, each
    // of these answers is sent as its text alone.
    for srv in [&f.default, &serve(Arm::Search)] {
        for (tool, args) in &calls {
            let r = mcp(srv, TEXT, tool, args);
            assert_eq!(r["isError"], false, "{tool}: {r}");
            assert!(!has_structured(&r), "{tool}: the header changes nothing");
        }
    }
    let frozen = serve(Arm::Search1);
    for (tool, args) in &calls {
        let mut args = args.clone();
        let first = mcp(&frozen, Header::None, tool, &args);
        assert_eq!(first["isError"], false, "{tool}: {first}");
        args["snapshot"] = first["structuredContent"]["snapshot"].clone();
        let plain = mcp_body(&frozen, Header::None, tool, &args);
        let with = mcp_body(&frozen, TEXT, tool, &args);
        assert_eq!(without_cursors(&with), without_cursors(&plain), "{tool}");
        let r = mcp(&frozen, TEXT, tool, &args);
        assert!(has_structured(&r), "{tool}: the JSON is gone");
        // The text that would have gone alone does not say what the JSON
        // says: the commit of the listing, of the file.
        let commit = format!("commit {}", f.tip);
        assert!(!text(&r).contains(&commit), "{tool}: {}", text(&r));
    }
    // The control of that: the default arm's text says it.
    let r = mcp(&f.default, TEXT, "list_tree", &json!({"repo": REPO}));
    assert!(text(&r).contains(&format!("(commit {})", f.tip)));
}
