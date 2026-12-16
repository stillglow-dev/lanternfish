//! The file finder `/find` (design `web-ui.md` §17.3, §17.8), and the
//! guards every UI route keeps, checked for `/find` and `/explain`.
//!
//! - The exact `glob` arguments for the name and glob forms, `repo`, `ref`
//!   and `k` (a recording caller around the UI transport), and no call
//!   without `q` (also through the query log, transport `ui`).
//! - Rows: files link pinned at the row's commit, other kinds are not
//!   linked; `k_limit` offers "more", `cap` a notice without it; a
//!   non-UTF-8 path keeps the answer incomplete.
//! - Rewrite links only from `canon`'s suggestion, in the glob form.
//! - The form's fields in canonical order, hidden values exact.
//! - Hostile paths escaped, the page skeleton independent of names; a
//!   seeded fuzz of the query string.
//! - Signed-out redirect, security headers, the fetch-metadata policy and
//!   the unknown-path answers for both new routes.

#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/fuzz.rs"]
mod fuzz;
#[path = "support/web.rs"]
mod web;

use std::sync::Arc;

use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::ManualClock;
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::error::ToolError;
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::StaticSource;
use lanternfish_server::tools;
use lanternfish_server::web::find::{FindView, build, find_args};
use lanternfish_server::web::url::{FindParams, decode_query};
use rand::Rng;
use serde_json::{Value, json};
use web::{
    ALICE, BOB, Srv, Tok, core, fixture, html_tokens, same_origin, serve, tokens, urls, visibility,
};

// ------------------------------------------------------------- helpers

/// The finder parameters of a query string.
fn params(q: &str) -> FindParams {
    FindParams::from_pairs(&decode_query(q).unwrap())
}

/// Build a finder page through the UI transport as alice, recording every
/// `(tool, arguments)`.
fn recorded(core: &Core, p: &FindParams) -> (FindView, Vec<(String, Value)>) {
    let mut log = Vec::new();
    let mut call = |tool: &str, args: &Value| -> Result<Value, ToolError> {
        log.push((tool.to_string(), args.clone()));
        tools::call_as(
            core,
            &Principal::user("alice"),
            tool,
            args,
            CancelToken::new(),
            true,
        )
        .map(|o| o.structured)
    };
    let v = build(&mut call, p);
    (v, log)
}

fn commit(repo: &str, rf: &str) -> String {
    fixture()
        .manifest
        .repo(repo)
        .unwrap()
        .refs
        .iter()
        .find(|r| r.name == rf)
        .unwrap()
        .commit
        .clone()
}

/// The `<tr class="r">` row holding `needle`.
fn row_of<'a>(t: &'a str, needle: &str) -> &'a str {
    let i = t.find(needle).unwrap_or_else(|| panic!("{needle}: {t}"));
    let a = t[..i].rfind("<tr class=\"r\"").unwrap();
    let b = i + t[i..].find("</tr>").unwrap();
    &t[a..b]
}

/// A core over the fixtures with `budgets`.
fn core_budgets(b: Budgets) -> Core {
    let clock = Arc::new(ManualClock::fixed());
    Core::with_config(
        Arc::new(StaticSource::new(fixture().snap.clone())),
        visibility(),
        clock,
        CoreConfig {
            budgets: b,
            ..Default::default()
        },
    )
}

/// The query-log file of a server; `(transport, tool)` of each line after
/// the first `from`.
fn log_server() -> (Srv, std::path::PathBuf, tempfile::TempDir) {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("key");
    std::fs::write(&key, "ab".repeat(32)).unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    let path = dir.path().join("log.jsonl");
    let log = Arc::new(
        lanternfish_server::query_log::QueryLog::open(
            &path,
            &key,
            1 << 20,
            Arc::new(ManualClock::fixed()),
        )
        .unwrap(),
    );
    let s = serve(core(), tokens(), None, move |cfg| cfg.query_log = Some(log));
    (s, path, dir)
}

fn log_lines(path: &std::path::Path) -> Vec<(String, String)> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|l| {
            let v: Value = serde_json::from_str(l).unwrap();
            (
                v["transport"].as_str().unwrap().to_string(),
                v["tool"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

// --------------------------------------------------------------- calls

#[test]
fn the_glob_arguments_are_exactly_the_documented_ones() {
    let c = core();
    for (q, want) in [
        ("q=http_client", json!({"pattern": "**/*http_client*"})),
        ("q=cmd%2Fma", json!({"pattern": "**/*cmd/ma*"})),
        ("q=src%2F*.go", json!({"pattern": "src/*.go"})),
        ("q=%7Ba%2Cb%7D", json!({"pattern": "{a,b}"})),
        (
            "q=*.go&repo=fixtures%2Falpha",
            json!({"pattern": "*.go", "scope": {"repos": ["fixtures/alpha"]}}),
        ),
        (
            "ref=feature-x&q=feature",
            json!({"pattern": "**/*feature*", "refs": ["feature-x"]}),
        ),
        (
            "k=3&ref=main&repo=fixtures%2Falpha&q=x",
            json!({"pattern": "**/*x*", "scope": {"repos": ["fixtures/alpha"]}, "refs": ["main"], "k": 3}),
        ),
        ("q=x&k=many", json!({"pattern": "**/*x*", "k": "many"})),
        // Nothing is trimmed or re-spelled.
        ("q=+a+", json!({"pattern": "**/* a *"})),
    ] {
        let p = params(q);
        let (_, log) = recorded(&c, &p);
        assert_eq!(log, vec![("glob".to_string(), want.clone())], "{q}");
        assert_eq!(find_args(&p), Some(want), "{q}");
    }
    // No `q`: no call, whatever else is given.
    for q in ["", "repo=fixtures%2Falpha", "ref=main&k=4", "q="] {
        let (v, log) = recorded(&c, &params(q));
        assert!(log.is_empty(), "{q}");
        assert!(v.page.is_none(), "{q}");
    }
}

#[test]
fn an_empty_box_makes_no_call_and_each_search_one_ui_line() {
    let (s, path, _d) = log_server();
    let c = s.sign_in(ALICE);
    let mut n = log_lines(&path).len();
    for u in ["/find", "/find?repo=fixtures%2Falpha&ref=main", "/find?q="] {
        let r = s.get(u, Some(&c), &[]);
        assert_eq!(r.status, 200, "{u}");
        assert!(r.text().contains("Finding files"), "{u}: the glob summary");
        assert_eq!(log_lines(&path).len(), n, "{u}: no call");
    }
    for u in [
        "/find?q=http_client",
        "/find?q=%2Fsrc%2F*.go",
        "/find?q=x&repo=fixtures%2Fnope",
    ] {
        s.get(u, Some(&c), &[]);
        let lines = log_lines(&path);
        assert_eq!(
            lines[n..].to_vec(),
            vec![("ui".to_string(), "glob".to_string())],
            "{u}"
        );
        n = lines.len();
    }
}

// ---------------------------------------------------------------- rows

#[test]
fn rows_link_pinned_files_and_never_other_kinds() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let r = s.get("/find?q=http_client", Some(&c), &[]);
    assert_eq!(r.status, 200);
    let t = r.text();
    html_tokens(&t);
    assert!(
        t.contains("Pattern sent: <code>**/*http_client*</code>"),
        "{t}"
    );
    let main = commit("fixtures/alpha", "refs/heads/main");
    let want = format!(
        "href=\"/file?repo=fixtures%2Falpha&amp;ref=refs%2Fheads%2Fmain&amp;path=src%2Fhttp_client.go&amp;at={main}\""
    );
    assert!(t.contains(&want), "{t}");
    // One heading per repo and ref, each linking to its root at that ref.
    for repo in [
        "fixtures%2Falpha",
        "fixtures%2Falpha-fork",
        "fixtures%2Fvendorer",
    ] {
        assert!(t.contains(&format!("<h2 class=\"gh\"><a class=\"repo\" href=\"/tree?repo={repo}&amp;ref=refs%2Fheads%2F")), "{repo}");
    }
    // The directory link.
    let row = row_of(&t, "vendor/github.com/acme/alpha/src/http_client.go");
    assert!(row.contains("href=\"/tree?repo=fixtures%2Fvendorer&amp;ref=refs%2Fheads%2Ftrunk&amp;path=vendor%2Fgithub.com%2Facme%2Falpha%2Fsrc\">directory</a>"), "{row}");
    assert!(t.contains("Complete"));
    // Symlinks and submodules are shown as what they are, never linked.
    let t = s
        .get("/find?q=link&repo=fixtures%2Fedge", Some(&c), &[])
        .text();
    for p in ["link_to_crlf", "dangling_link"] {
        let row = row_of(&t, p);
        assert!(row.contains("<span class=\"nolink path\">"), "{row}");
        assert!(row.contains(">symlink<"), "{row}");
        assert!(!row.contains("/file?"), "{row}");
    }
    let t = s
        .get("/find?q=submodule&repo=fixtures%2Fedge", Some(&c), &[])
        .text();
    let row = row_of(&t, "vendor/submodule");
    assert!(
        row.contains(">submodule<") && !row.contains("/file?"),
        "{row}"
    );
    // A file content search would skip says why.
    let t = s
        .get("/find?q=binary&repo=fixtures%2Fedge", Some(&c), &[])
        .text();
    assert!(row_of(&t, "binary.bin").contains("not searchable: "), "{t}");
}

#[test]
fn a_non_utf8_match_keeps_the_answer_incomplete() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let t = s
        .get("/find?q=bad-*&repo=fixtures%2Fedge", Some(&c), &[])
        .text();
    assert!(t.contains("<details class=\"honesty\" open>"), "{t}");
    assert!(t.contains("Incomplete"), "{t}");
    assert!(t.contains("Skipped (1)"), "{t}");
    // A path matched but is not listed: the page must not say none did.
    assert!(!t.contains("No paths match."), "{t}");
    assert!(
        t.contains("No paths listed. This answer is incomplete"),
        "{t}"
    );
}

#[test]
fn name_form_text_with_a_slash_is_not_called_a_file_name() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let t = s.get("/find?q=cmd%2Fma", Some(&c), &[]).text();
    assert!(t.contains("Pattern sent: <code>**/*cmd/ma*</code>"), "{t}");
    assert!(!t.contains("files whose name contains the text</p>"), "{t}");
    assert!(t.contains("paths, not file names"), "{t}");
    let t = s.get("/find?q=main", Some(&c), &[]).text();
    assert!(t.contains("files whose name contains the text</p>"), "{t}");
    // The finder's landmark has a name, distinct from the header's.
    assert!(
        t.contains("role=\"search\" aria-label=\"Find a file\">"),
        "{t}"
    );
    assert!(
        t.contains("role=\"search\" aria-label=\"Search code\">"),
        "{t}"
    );
}

#[test]
fn k_limit_offers_more_and_cap_says_so_without_it() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let t = s.get("/find?q=http_client&k=1", Some(&c), &[]).text();
    assert!(t.contains("Incomplete: k_limit"), "{t}");
    assert!(
        t.contains("<a href=\"/find?q=http_client&amp;k=2#r1\">More files (k = 2)</a>"),
        "{t}"
    );
    assert!(t.contains("id=\"r0\""));
    // Following it: the next row exists under that id.
    let t2 = s.get("/find?q=http_client&k=2", Some(&c), &[]).text();
    assert!(t2.contains("id=\"r1\""));
    // A cut at the response size: a notice, the panel open, no "more".
    let small = serve(
        core_budgets(Budgets {
            response_bytes: 400,
            ..Budgets::default()
        }),
        tokens(),
        None,
        |_| {},
    );
    let c = small.sign_in(ALICE);
    let t = small.get("/find?q=**", Some(&c), &[]).text();
    assert!(t.contains("Incomplete: cap"), "{t}");
    assert!(
        t.contains("The list stopped at the response size limit"),
        "{t}"
    );
    assert!(!t.contains("More files"), "{t}");
    // A cut before the first row says nothing matched only if complete.
    let tiny = serve(
        core_budgets(Budgets {
            response_bytes: 1,
            ..Budgets::default()
        }),
        tokens(),
        None,
        |_| {},
    );
    let c = tiny.sign_in(ALICE);
    let t = tiny.get("/find?q=**", Some(&c), &[]).text();
    assert!(!t.contains("<tr class=\"r\""), "{t}");
    assert!(t.contains("Incomplete: cap"), "{t}");
    assert!(!t.contains("No paths match."), "{t}");
    assert!(
        t.contains("No paths listed. This answer is incomplete"),
        "{t}"
    );
}

#[test]
fn no_match_and_scope_labels() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let t = s.get("/find?q=zzNoSuchFile", Some(&c), &[]).text();
    assert!(t.contains("<p class=\"empty\">No paths match.</p>"), "{t}");
    // A ref without a repository: every repository that has it.
    let t = s.get("/find?q=feature&ref=feature-x", Some(&c), &[]).text();
    assert!(
        t.contains("ref feature-x, in every repository that has it"),
        "{t}"
    );
    assert!(t.contains("src/feature_x.go"), "{t}");
    // The × drops the scope and keeps the box.
    assert!(
        t.contains("<a class=\"chip-x\" href=\"/find?q=feature\""),
        "{t}"
    );
    let t = s
        .get("/find?q=x&repo=fixtures%2Falpha&ref=main", Some(&c), &[])
        .text();
    assert!(t.contains(">fixtures/alpha @ main</span>"), "{t}");
}

// ----------------------------------------------------------- refusals

#[test]
fn rewrite_links_follow_canon_in_the_glob_form_only() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    for (u, want) in [
        (
            "/find?q=%2Fsrc%2F*.go",
            Some(("/find?q=src%2F%2A.go", "src/*.go")),
        ),
        (
            "/find?q=src%2F%2F*.go",
            Some(("/find?q=src%2F%2A.go", "src/*.go")),
        ),
        (
            "/find?q=.%2F*.go&k=5",
            Some(("/find?q=%2A.go&amp;k=5", "*.go")),
        ),
        (
            "/find?q=x&ref=%40",
            Some(("/find?q=x&amp;ref=HEAD", "HEAD")),
        ),
        // The name form: the pattern is not the person's text.
        ("/find?q=a%2F%2Fb", None),
        // `..` gets no suggestion.
        ("/find?q=..%2F*.go", None),
    ] {
        let r = s.get(u, Some(&c), &[]);
        let t = r.text();
        assert!(r.status >= 400, "{u}: {}", r.status);
        assert!(t.contains("role=\"alert\""), "{u}");
        assert!(t.contains("Finding files"), "{u}: summary under a refusal");
        match want {
            Some((href, x)) => {
                assert!(
                    t.contains(&format!(
                        "<p class=\"rewrite\"><a href=\"{href}\">Try <code>{x}</code></a></p>"
                    )),
                    "{u}: {t}"
                );
                let follow = web::unescape(href);
                assert_eq!(s.get(&follow, Some(&c), &[]).status, 200, "{follow}");
            }
            None => assert!(!t.contains("class=\"rewrite\""), "{u}: {t}"),
        }
    }
}

// ---------------------------------------------------------------- form

/// The `name`/`value` pairs of the inputs of the form with `class`.
fn form_fields(t: &str, class: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut inside = false;
    for tok in html_tokens(t) {
        match tok {
            Tok::Open(n, a) if n == "form" => {
                inside = a.iter().any(|(k, v)| k == "class" && v == class);
            }
            Tok::Close(n) if n == "form" => inside = false,
            Tok::Open(n, a) if inside && n == "input" => {
                let get = |k: &str| {
                    a.iter()
                        .find(|(x, _)| x == k)
                        .map(|(_, v)| v.clone())
                        .unwrap_or_default()
                };
                out.push((get("name"), get("value")));
            }
            _ => {}
        }
    }
    out
}

#[test]
fn the_form_submits_canonical_exact_values() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let t = s
        .get(
            "/find?k=3&ref=main&q=x&repo=fixtures%2Falpha",
            Some(&c),
            &[],
        )
        .text();
    assert_eq!(
        form_fields(&t, "findform"),
        vec![
            ("q".into(), "x".into()),
            ("repo".into(), "fixtures/alpha".into()),
            ("ref".into(), "main".into()),
        ]
    );
    // Its own box id: the header's box keeps `q`.
    assert!(t.contains("<input id=\"fq\" name=\"q\""));
    assert!(t.contains("<input id=\"q\" name=\"q\""));
    // Absent values are not rendered.
    let t = s.get("/find?q=x", Some(&c), &[]).text();
    assert_eq!(form_fields(&t, "findform"), vec![("q".into(), "x".into())]);
    // Hidden values carry bidi characters as references (R8), never as
    // the `U+XXXX` text `attr` writes.
    let t = s
        .get("/find?q=x&repo=r%E2%80%AEx&ref=a%E2%80%AEb", Some(&c), &[])
        .text();
    assert!(t.contains("name=\"repo\" value=\"r&#x202E;x\""), "{t}");
    assert!(t.contains("name=\"ref\" value=\"a&#x202E;b\""), "{t}");
}

#[test]
fn every_page_links_the_finder() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    for u in ["/search", "/repos", "/find", "/explain"] {
        let t = s.get(u, Some(&c), &[]).text();
        assert!(t.contains("<a id=\"nav-find\" href=\"/find\""), "{u}");
    }
    let t = s.get("/find", Some(&c), &[]).text();
    assert!(t.contains("<a id=\"nav-find\" href=\"/find\" aria-current=\"page\">Find file</a>"));
    // /tree and /file carry the request's repo and ref, never `at`.
    for (u, want) in [
        (
            "/tree?repo=fixtures%2Falpha&ref=feature-x&path=src",
            "/find?repo=fixtures%2Falpha&amp;ref=feature-x",
        ),
        ("/tree?repo=fixtures%2Falpha", "/find?repo=fixtures%2Falpha"),
        (
            "/file?repo=fixtures%2Falpha&path=README.md",
            "/find?repo=fixtures%2Falpha",
        ),
    ] {
        let t = s.get(u, Some(&c), &[]).text();
        assert!(
            t.contains(&format!(
                "<a id=\"findhere\" href=\"{want}\">Find a file in this repository</a>"
            )),
            "{u}: {t}"
        );
    }
    let main = commit("fixtures/alpha", "refs/heads/main");
    let t = s
        .get(
            &format!(
                "/file?repo=fixtures%2Falpha&ref=refs%2Fheads%2Fmain&path=README.md&at={main}"
            ),
            Some(&c),
            &[],
        )
        .text();
    assert!(
        t.contains(
            "<a id=\"findhere\" href=\"/find?repo=fixtures%2Falpha&amp;ref=refs%2Fheads%2Fmain\">"
        ),
        "{t}"
    );
}

// ------------------------------------------------------------ escaping

const HOSTILE_PATHS: [&str; 4] = [
    "<script>alert('x').go",
    "q\"uote'&amp.go",
    "rtl\u{202E}cod.go",
    "<b>x</b>/deep.go",
];
const BENIGN_PATHS: [&str; 4] = ["aaaaa.go", "bbbbb.go", "ccccc.go", "ddd/deep.go"];

fn served_corpus(name: &str, paths: [&'static str; 4]) -> (Srv, tempfile::TempDir) {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let files: corpus::Files = paths
        .iter()
        .map(|p| (*p, "package x\n".to_string()))
        .collect();
    let m = corpus::make_corpus(
        &dir.path().join(name),
        "t",
        vec![("h/r", "main", vec![("main", files)])],
    );
    let snap = corpus::build_index(&m, &dir.path().join(format!("{name}-idx")));
    let s = serve(web::all_visible_core(&snap), tokens(), None, |_| {});
    (s, dir)
}

/// The tag and attribute-name sequence without the writer's placeholder
/// spans (`<span class="ph">U+XXXX</span>`).
fn strip_ph(t: &str) -> Vec<String> {
    let toks = html_tokens(t);
    let mut out = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        match &toks[i] {
            Tok::Open(n, a) if n == "span" && a == &[("class".to_string(), "ph".to_string())] => {
                i += 3;
                continue;
            }
            Tok::Open(n, a) => out.push(format!(
                "<{n}{}>",
                a.iter().map(|(k, _)| format!(" {k}")).collect::<String>()
            )),
            Tok::Close(n) => out.push(format!("</{n}>")),
            Tok::Text(_) => {}
        }
        i += 1;
    }
    out
}

#[test]
fn hostile_paths_are_escaped_and_change_no_tag() {
    let (h, _d1) = served_corpus("hostile", HOSTILE_PATHS);
    let (b, _d2) = served_corpus("benign", BENIGN_PATHS);
    let (ch, cb) = (h.sign_in(ALICE), b.sign_in(ALICE));
    for u in [
        "/find?q=.go",
        "/find?q=**",
        "/find?q=**&k=2",
        "/find?q=*.go&repo=h%2Fr",
    ] {
        let th = h.get(u, Some(&ch), &[]).text();
        let tb = b.get(u, Some(&cb), &[]).text();
        assert_eq!(strip_ph(&th), strip_ph(&tb), "{u}");
        for x in urls(&th) {
            assert!(same_origin(&x), "{u}: {x}");
        }
        if u == "/find?q=**" {
            assert!(th.contains("&lt;script&gt;alert(&#39;x&#39;).go"), "{th}");
            assert!(th.contains("q&quot;uote&#39;&amp;amp.go"), "{th}");
            assert!(
                th.contains("rtl<span class=\"ph\">U+202E</span>cod.go"),
                "{th}"
            );
            assert!(!th.contains('\u{202E}'), "no raw bidi control");
            // The link carries the real name, percent-encoded.
            assert!(th.contains("path=rtl%E2%80%AEcod.go"), "{th}");
        }
    }
    // A hostile query string: escaped in the box, the sent pattern and the
    // title; the skeleton is the benign one.
    let tb = b.get("/find?q=plainq", Some(&cb), &[]).text();
    for q in ["<b>\"x'&y", "\u{202E}x", "</form><script>"] {
        let u = format!("/find?q={}", web::enc(q));
        let th = b.get(&u, Some(&cb), &[]).text();
        assert_eq!(strip_ph(&th), strip_ph(&tb), "{q:?}");
        assert!(th.contains("Pattern sent: <code>**/*"), "{q:?}");
    }
}

#[test]
fn seeded_fuzz_of_the_query_string() {
    // Pure: parse, print, parse; arguments are total.
    fuzz::run_div("web_find_params", 20, |rng, i| {
        let mut parts = Vec::new();
        for _ in 0..rng.random_range(0..6) {
            let k = ["q", "repo", "ref", "k", "zz", "jump"][rng.random_range(0..6)];
            let v = match rng.random_range(0..3) {
                0 => fuzz::input(rng),
                1 => fuzz::adversarial(rng),
                _ => String::new(),
            };
            parts.push(format!("{k}={}", web::enc(&v)));
        }
        let qs = parts.join("&");
        let ctx = format!("case {i}: {qs:?}");
        let p = params(&qs);
        let u = p.url();
        let back =
            FindParams::from_pairs(&decode_query(u.split_once('?').map_or("", |x| x.1)).unwrap());
        assert_eq!(back, p, "{ctx}");
        assert_eq!(find_args(&p).is_some(), p.q.is_some(), "{ctx}");
        let (st, page) = lanternfish_server::web::find::render(
            &p,
            &FindView { page: None },
            &lanternfish_server::web::asset_paths(),
            Some(("u", "c")),
        );
        assert_eq!(st, 200, "{ctx}");
        html_tokens(&page);
    });
    // Served: a smaller seeded sample through the whole stack.
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(BOB);
    fuzz::run_div("web_find_served", 500, |rng, i| {
        let q = match rng.random_range(0..3) {
            0 => fuzz::input(rng),
            1 => fuzz::adversarial(rng),
            _ => fuzz::mutate(rng, "src/**/*.go"),
        };
        let mut u = format!("/find?q={}", web::enc(&q));
        if rng.random_range(0..2) == 0 {
            u.push_str(&format!("&ref={}", web::enc(&fuzz::input(rng))));
        }
        if rng.random_range(0..3) == 0 {
            u.push_str("&repo=fixtures%2Falpha");
        }
        let r = s.get(&u, Some(&c), &[]);
        let ctx = format!("case {i}: {u}");
        assert!(
            [200, 400, 404].contains(&r.status),
            "{ctx}: {}\n{}",
            r.status,
            r.text()
        );
        let t = r.text();
        html_tokens(&t);
        for x in urls(&t) {
            assert!(same_origin(&x), "{ctx}: {x}");
        }
    });
}

// -------------------------------------------------------------- guards

#[test]
fn guards_hold_on_both_new_routes() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    // Signed out: one 303 with the rebuilt return URL, before any call.
    for (u, loc) in [
        (
            "/find?zz=1&k=2&q=x&jump=4",
            "/login?return_to=%2Ffind%3Fq%3Dx%26k%3D2",
        ),
        ("/find", "/login?return_to=%2Ffind"),
        (
            "/explain?lpf=all&zz=1&q=a+b",
            "/login?return_to=%2Fexplain%3Fq%3Da%2Bb%26lpf%3Dall",
        ),
    ] {
        let r = s.get(u, None, &[]);
        assert_eq!(r.status, 303, "{u}");
        assert_eq!(r.header("location"), Some(loc), "{u}");
        assert!(r.header("set-cookie").is_none(), "{u}");
    }
    // A stale cookie is the same answer.
    let r = s.get("/find?q=x", Some("lf_session=nope"), &[]);
    assert_eq!(
        r.header("location"),
        Some("/login?return_to=%2Ffind%3Fq%3Dx")
    );
    // The security headers on the pages and their error answers.
    for u in [
        "/find",
        "/find?q=http_client",
        "/find?q=%2Fa*",
        "/find?q=%zz",
        "/explain",
        "/explain?q=HttpClient",
        "/explain?q=%22x",
        "/explain?q=%zz",
    ] {
        let r = s.get(u, Some(&c), &[]);
        let ctx = format!("{u} {}", r.status);
        assert_eq!(
            r.header("content-security-policy"),
            Some(lanternfish_server::web::CSP),
            "{ctx}"
        );
        assert_eq!(r.header("x-content-type-options"), Some("nosniff"), "{ctx}");
        assert_eq!(r.header("x-frame-options"), Some("DENY"), "{ctx}");
        assert_eq!(r.header("referrer-policy"), Some("same-origin"), "{ctx}");
        assert_eq!(
            r.header("cross-origin-opener-policy"),
            Some("same-origin"),
            "{ctx}"
        );
        assert_eq!(
            r.header("cross-origin-resource-policy"),
            Some("same-origin"),
            "{ctx}"
        );
        assert_eq!(r.header("cache-control"), Some("no-store"), "{ctx}");
        assert_eq!(r.header("vary"), Some("Cookie"), "{ctx}");
        assert_eq!(
            r.header("content-type"),
            Some("text/html; charset=utf-8"),
            "{ctx}"
        );
        // No inline script or style.
        let t = r.text();
        assert!(!t.contains("<script>") && !t.contains("style="), "{ctx}");
        assert!(!t.contains("<style"), "{ctx}");
    }
    assert_eq!(s.get("/find?q=%zz", Some(&c), &[]).status, 400);
    assert_eq!(s.get("/explain?q=%zz", Some(&c), &[]).status, 400);
    // Fetch metadata: a cross-site subresource is refused, a cross-site
    // top-level navigation served.
    for u in ["/find?q=x", "/explain?q=x"] {
        let r = s.get(
            u,
            Some(&c),
            &[
                ("Sec-Fetch-Site", "cross-site"),
                ("Sec-Fetch-Dest", "iframe"),
            ],
        );
        assert_eq!(r.status, 403, "{u}");
        let r = s.get(
            u,
            Some(&c),
            &[
                ("Sec-Fetch-Site", "cross-site"),
                ("Sec-Fetch-Mode", "navigate"),
                ("Sec-Fetch-Dest", "document"),
            ],
        );
        assert_eq!(r.status, 200, "{u}");
        for (host, want) in [("evil.test", 403), ("localhost", 400)] {
            let cookie = c.as_str();
            let r = web::raw(
                &s.addr,
                "GET",
                u,
                &[("Host", host), ("Cookie", cookie)],
                b"",
            );
            // 403: DNS rebinding (the listener's allowlist, R128); 400: an
            // allowed name that is not the public authority (the UI's).
            assert_eq!(r.status, want, "{u}: Host {host}");
        }
    }
    // Other spellings keep the API router's answers.
    let api = serve(core(), tokens(), None, |cfg| cfg.ui = None);
    for path in ["/find/", "/explain/", "/find/x", "/FIND"] {
        let (a, b) = (s.get(path, None, &[]), api.get(path, None, &[]));
        assert_eq!((a.status, &a.body), (b.status, &b.body), "{path}");
        assert!(a.header("content-security-policy").is_none(), "{path}");
    }
}
