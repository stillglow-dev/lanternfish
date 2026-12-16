//! Repository and directory browsing (design `web-ui.md` §15), in process
//! on `127.0.0.1:0` over the fixtures and generated corpora: the
//! repository list and its paging, the directory view, the README, search
//! integration and its escaping, hostile names, and leak checks that pin
//! "unreadable" to "does not exist". The A-versus-R oracle over the whole
//! browse battery is `leak::ui_browse_pages_equal_the_oracle`.

#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/web.rs"]
mod web;

use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};

use lanternfish_server::admission::CancelToken;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::principal::Principal;
use lanternfish_server::search_code::{SearchCodeArgs, compile};
use lanternfish_server::snapshot::IndexSnapshot;
use lanternfish_server::tools;
use lanternfish_server::visibility::RefSetVisibility;
use lanternfish_server::web::browse::{repos_args, scope_prefix};
use lanternfish_server::web::url::ReposParams;
use serde_json::{Value, json};
use web::*;

// ---------------------------------------------------------------- helpers

/// Every `href` of a page.
fn hrefs(html: &str) -> Vec<String> {
    html_tokens(html)
        .into_iter()
        .filter_map(|t| match t {
            Tok::Open(_, a) => a.into_iter().find(|(k, _)| k == "href").map(|(_, v)| v),
            _ => None,
        })
        .collect()
}

/// The repos of a repository list page, from its row links and unlinked
/// row names, in page order.
fn listed(html: &str) -> Vec<String> {
    let toks = html_tokens(html);
    let mut out = Vec::new();
    let mut in_row = false;
    for (i, t) in toks.iter().enumerate() {
        match t {
            Tok::Open(n, a) if n == "tr" => {
                in_row = a.iter().any(|(k, v)| k == "class" && v == "r");
            }
            Tok::Open(n, a)
                if in_row
                    && (n == "a" || n == "span")
                    && a.iter().any(|(k, v)| k == "class" && v == "repo") =>
            {
                if let Some(Tok::Text(x)) = toks.get(i + 1) {
                    out.push(unescape(x));
                }
                in_row = false;
            }
            _ => {}
        }
    }
    out
}

/// The `(name, kind)` rows of a directory page, `..` included.
fn entries(html: &str) -> Vec<(String, String)> {
    let toks = html_tokens(html);
    let mut out = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        if let Tok::Open(n, a) = &toks[i]
            && n == "tr"
            && a.iter().any(|(k, v)| k == "class" && v == "r")
        {
            // <td><a|span>name</a|span></td><td class="kind">kind</td>
            let name = match (&toks[i + 2], &toks[i + 3]) {
                (Tok::Open(_, _), Tok::Text(t)) => unescape(t),
                _ => panic!("row shape at {i}"),
            };
            let k = toks[i..]
                .iter()
                .position(|t| matches!(t, Tok::Open(n, a) if n == "td" && a.iter().any(|(k, v)| k == "class" && v == "kind")))
                .unwrap();
            let kind = match &toks[i + k + 1] {
                Tok::Text(t) => t.clone(),
                _ => String::new(),
            };
            out.push((name, kind));
        }
        i += 1;
    }
    out
}

/// The `(name, value)` of every input of the form with `class`, in order.
fn form_fields(html: &str, class: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut inside = false;
    for t in html_tokens(html) {
        match t {
            Tok::Open(n, a) if n == "form" => {
                inside = a.iter().any(|(k, v)| k == "class" && v == class);
            }
            Tok::Open(n, a) if inside && n == "input" => {
                let get = |w: &str| a.iter().find(|(k, _)| k == w).map(|(_, v)| v.clone());
                if let Some(name) = get("name") {
                    out.push((name, decode_refs(&get("value").unwrap_or_default())));
                }
            }
            Tok::Close(n) if n == "form" => inside = false,
            _ => {}
        }
    }
    out
}

/// The `value` of the input with `id`.
fn input_value(html: &str, id: &str) -> Option<String> {
    html_tokens(html).into_iter().find_map(|t| match t {
        Tok::Open(n, a) if n == "input" && a.iter().any(|(k, v)| k == "id" && v == id) => {
            a.into_iter().find(|(k, _)| k == "value").map(|(_, v)| v)
        }
        _ => None,
    })
}

/// A HTML attribute value with its hexadecimal character references
/// decoded, as a browser does.
fn decode_refs(v: &str) -> String {
    let mut out = String::new();
    let mut rest = v;
    while let Some(i) = rest.find("&#x") {
        out.push_str(&rest[..i]);
        let e = rest[i..].find(';').unwrap() + i;
        let cp = u32::from_str_radix(&rest[i + 3..e], 16).unwrap();
        out.push(char::from_u32(cp).unwrap());
        rest = &rest[e + 1..];
    }
    out.push_str(rest);
    out
}

fn tool(core: &lanternfish_server::core::Core, who: &str, name: &str, args: Value) -> Value {
    tools::call(core, &Principal::user(who), name, &args, CancelToken::new())
        .map(|o| o.structured)
        .unwrap_or_else(|e| e.to_json())
}

/// Serve the fixtures with these per-principal rules; tokens `tok-<id>`.
fn rules_srv(rules: &[(&str, &[&str])]) -> (Srv, Vec<String>) {
    let vis =
        RefSetVisibility::from_rules(rules.iter().copied(), ManualClock::fixed().now()).unwrap();
    let toks: Vec<(String, String, String)> = rules
        .iter()
        .map(|(id, _)| {
            (
                format!("tok-{id}-0123456789"),
                id.to_string(),
                format!("{id}@example.test"),
            )
        })
        .collect();
    let t: Vec<(&str, &str, &str)> = toks
        .iter()
        .map(|(a, b, c)| (a.as_str(), b.as_str(), c.as_str()))
        .collect();
    let s = serve(
        core_with(&fixture().snap, Arc::new(vis)),
        tokens_for(&t),
        None,
        |_| {},
    );
    let cookies = toks.iter().map(|(tok, _, _)| s.sign_in(tok)).collect();
    (s, cookies)
}

// ------------------------------------------------------ repository list

#[test]
fn repo_list_rows_filters_and_links() {
    let s = serve(core(), tokens(), None, |_| {});
    let (a, b) = (s.sign_in(ALICE), s.sign_in(BOB));
    let r = s.get("/repos", Some(&a), &[]);
    assert_eq!(r.status, 200);
    let t = r.text();
    let all: Vec<String> = fixture()
        .manifest
        .repos
        .iter()
        .map(|r| r.repo_id.clone())
        .collect();
    assert_eq!(listed(&t), all, "every readable repo, in byte order");
    assert!(
        t.contains("<details class=\"honesty\"><summary><span class=\"ok\"><strong>Complete</strong></span> · Showing 4 repositories</summary>"),
        "{t}"
    );
    assert!(t.contains("<a class=\"repo\" href=\"/tree?repo=fixtures%2Falpha\">"));
    assert!(t.contains("<span title=\"refs/heads/main\">main</span>"));
    // One heading per host on the page.
    assert_eq!(
        t.matches("<a href=\"/repos?host=fixtures\">fixtures</a>")
            .count(),
        1
    );
    assert!(t.contains("<a href=\"/repos\" aria-current=\"page\">Repositories</a>"));
    assert!(!t.contains(">Next page</a>"));
    // bob cannot read the fork.
    let tb = s.get("/repos", Some(&b), &[]).text();
    assert_eq!(
        listed(&tb),
        all.iter()
            .filter(|r| *r != "fixtures/alpha-fork")
            .cloned()
            .collect::<Vec<_>>()
    );
    // The filter is a literal, ASCII case-insensitive substring.
    for (q, want) in [
        ("q=ALPHA", vec!["fixtures/alpha", "fixtures/alpha-fork"]),
        ("q=a.p", vec![]),
        ("q=ha-f", vec!["fixtures/alpha-fork"]),
        ("host=fixtures&q=edge", vec!["fixtures/edge"]),
        ("host=fixture", vec![]),
        (
            "after=fixtures%2Falpha",
            vec!["fixtures/alpha-fork", "fixtures/edge", "fixtures/vendorer"],
        ),
        (
            "after=fixtures%2Fb",
            vec!["fixtures/edge", "fixtures/vendorer"],
        ),
        ("after=g", vec![]),
    ] {
        let t = s.get(&format!("/repos?{q}"), Some(&a), &[]).text();
        assert_eq!(listed(&t), want, "{q}");
        if want.is_empty() {
            assert!(t.contains("<p class=\"empty\">No repositories.</p>"), "{q}");
        }
    }
    // The filter form keeps its value and the host, and works without
    // JavaScript.
    let t = s.get("/repos?host=fixtures&q=al", Some(&a), &[]).text();
    assert!(t.contains("<form class=\"filter\" method=\"get\" action=\"/repos\" role=\"search\" aria-label=\"Filter repositories\">"));
    assert_eq!(input_value(&t, "rq").as_deref(), Some("al"));
    assert!(t.contains("<input type=\"hidden\" name=\"host\" value=\"fixtures\">"));
    // A bad argument is a person-facing error with the code in small print.
    let r = s.get("/repos?host=a%2Fb", Some(&a), &[]);
    assert_eq!(r.status, 400);
    let t = r.text();
    assert!(
        t.contains("error code <code>invalid_argument</code>"),
        "{t}"
    );
    assert!(t.contains("This address is missing something"), "{t}");
}

/// The repository list is one `list_repos` call, and the page shows
/// exactly its rows.
#[test]
fn repo_list_equals_the_tool_answer() {
    let s = serve(core(), tokens(), None, |_| {});
    let b = s.sign_in(BOB);
    for p in ["", "q=a", "after=fixtures%2Falpha", "host=fixtures&q=E"] {
        let t = s.get(&format!("/repos?{p}"), Some(&b), &[]).text();
        let params =
            ReposParams::from_pairs(&lanternfish_server::web::url::decode_query(p).unwrap());
        let v = tool(&core(), "bob", "list_repos", repos_args(&params));
        let names: Vec<String> = v["results"]["repos"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["repo"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(listed(&t), names, "{p}");
    }
}

/// A repo whose default branch the principal cannot read is listed with
/// its state, links to its root, and the root page offers the readable
/// refs.
#[test]
fn hidden_default_branch_is_listed_with_its_reason() {
    let (s, c) = rules_srv(&[(
        "carol",
        &["fixtures/alpha@refs/heads/feature-x", "fixtures/edge"],
    )]);
    let t = s.get("/repos", Some(&c[0]), &[]).text();
    assert_eq!(listed(&t), ["fixtures/alpha", "fixtures/edge"]);
    assert!(
        t.contains("default branch not readable <code>no_visible_default</code>"),
        "{t}"
    );
    let r = s.get("/tree?repo=fixtures%2Falpha", Some(&c[0]), &[]);
    assert_eq!(r.status, 404);
    let t = r.text();
    assert!(t.contains("error code <code>unknown_ref</code>"));
    assert!(t.contains("This repository has no branch or tag by that name"));
    assert!(t.contains("Readable branches and tags"));
    let links: Vec<String> = hrefs(&t)
        .into_iter()
        .filter(|h| h.starts_with("/tree?") && h.contains("ref="))
        .collect();
    assert_eq!(
        links,
        ["/tree?repo=fixtures%2Falpha&ref=refs%2Fheads%2Ffeature-x"]
    );
    // A ref named that does not exist (or is hidden) gets the same list.
    let r = s.get("/tree?repo=fixtures%2Falpha&ref=main", Some(&c[0]), &[]);
    assert_eq!(r.status, 404);
    let t = r.text();
    assert!(t.contains("Readable branches and tags"), "{t}");
    assert!(
        t.contains("<title>Ref not found: fixtures/alpha · lanternfish</title>"),
        "{t}"
    );
    // A repository carol cannot read gets exactly the not-found page: no
    // list.
    let t = s
        .get(
            "/tree?repo=fixtures%2Falpha-fork&ref=main",
            Some(&c[0]),
            &[],
        )
        .text();
    assert!(!t.contains("Readable branches"), "{t}");
    assert!(t.contains("<title>Repository not found: fixtures/alpha-fork · lanternfish</title>"));
}

/// Paging over 205 readable repos and 52 whose default is hidden: every
/// page but the last says it is not the whole list, and following Next
/// gives every repo exactly once.
#[test]
fn repo_list_pages_are_honest_and_whole() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let ids: Vec<(String, bool)> = (0..205)
        .map(|i| (format!("p/r{i:03}"), false))
        .chain((0..52).map(|i| (format!("q/r{i:03}"), true)))
        .collect();
    let specs: Vec<corpus::RepoSpec> = ids
        .iter()
        .map(|(id, two)| {
            let id: &'static str = Box::leak(id.clone().into_boxed_str());
            let mut b: Vec<corpus::Branch> = vec![("main", vec![("a.txt", "x\n".to_string())])];
            if *two {
                b.push(("side", vec![("b.txt", "y\n".to_string())]));
            }
            (id, "main", b)
        })
        .collect();
    let m = corpus::make_corpus(dir.path(), "t", specs);
    let snap = corpus::build_index(&m, &dir.path().join("idx"));
    let mut rules: Vec<String> = vec!["p/*".into(), "q/*".into()];
    for (id, two) in &ids {
        if *two {
            rules.push(format!("!{id}@refs/heads/main"));
        }
    }
    let r: Vec<&str> = rules.iter().map(String::as_str).collect();
    let vis =
        RefSetVisibility::from_rules([("alice", &r[..])], ManualClock::fixed().now()).unwrap();
    let s = serve(core_with(&snap, Arc::new(vis)), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let mut url = "/repos".to_string();
    let mut seen: Vec<String> = Vec::new();
    let mut pages = 0;
    loop {
        let t = s.get(&url, Some(&c), &[]).text();
        pages += 1;
        let rows = listed(&t);
        assert!(!rows.is_empty(), "{url}");
        // The default budgets: the answer has no `budget_profile`, and the
        // shared panel prints no budget line (rank-ui step 2).
        assert!(!t.contains(">budget: "), "{url}: {t}");
        seen.extend(rows);
        let next = hrefs(&t)
            .into_iter()
            .find(|h| h.starts_with("/repos?after="));
        match next {
            Some(n) => {
                // Paging is not a shortfall: a calm, collapsed panel and a
                // Next link above and below the list.
                assert!(t.contains("<summary><span class=\"ok\"><strong>Complete</strong></span> · Showing 100 repositories · more on the next page</summary>"), "{url}: {t}");
                assert!(!t.contains("<details class=\"honesty\" open>"));
                assert_eq!(t.matches(" rel=\"next\">Next page</a>").count(), 2);
                assert!(!t.contains("pass next_after"));
                url = n;
            }
            None => {
                assert!(t.contains("<strong>Complete</strong>"), "{url}");
                break;
            }
        }
        assert!(pages < 10);
    }
    assert_eq!(pages, 3, "100 rows a page");
    let want: Vec<String> = ids.iter().map(|(i, _)| i.clone()).collect();
    assert_eq!(seen, want, "every repo once, in order");
}

fn program(query: &str) -> lanternfish_server::program::Program {
    let a: SearchCodeArgs =
        serde_json::from_value(json!({"query": query, "syntax": "zoekt"})).unwrap();
    compile(&a)
        .unwrap_or_else(|e| panic!("{query}: {e:?}"))
        .program
}

// ------------------------------------------------------- directory view

#[test]
fn tree_root_subdirectory_readme_and_switcher() {
    let s = serve(core(), tokens(), None, |_| {});
    let a = s.sign_in(ALICE);
    let r = s.get("/tree?repo=fixtures%2Falpha", Some(&a), &[]);
    assert_eq!(r.status, 200);
    let t = r.text();
    let rows = entries(&t);
    // Directories first, then files, each in byte order; no `..` at the root.
    let kinds: Vec<&str> = rows.iter().map(|(_, k)| k.as_str()).collect();
    let first_file = kinds.iter().position(|k| *k != "dir").unwrap();
    assert!(kinds[..first_file].iter().all(|k| *k == "dir"));
    assert!(kinds[first_file..].iter().all(|k| *k != "dir"));
    assert!(rows.iter().all(|(n, _)| n != ".."));
    let want = tool(
        &core(),
        "alice",
        "list_tree",
        json!({"repo": "fixtures/alpha"}),
    );
    let n = want["results"]["entries"].as_array().unwrap().len();
    assert_eq!(rows.len(), n);
    assert!(t.contains(&format!(
        "<strong>Complete</strong></span> · {n} entries</summary>"
    )));
    // The header: host / name, then the switcher and commit.
    assert!(t.contains("<h1 class=\"rh\"><span class=\"rh-host\">fixtures</span><span class=\"sep\"> / </span><a class=\"rh-name\" href=\"/tree?repo=fixtures%2Falpha\">alpha</a></h1>"), "{t}");
    assert!(rows.iter().any(|(n, k)| n == "src/" && k == "dir"));
    // The README, as escaped plain text.
    assert!(t.contains("<section class=\"readme\" aria-label=\"README\"><h2><a href=\"/file?repo=fixtures%2Falpha&amp;path=README.md\">README.md</a></h2><pre class=\"readme-text\">"));
    // The switcher posts back to /tree, with the default branch selected.
    assert!(t.contains("<form class=\"refsw\" method=\"get\" action=\"/tree\"><input type=\"hidden\" name=\"repo\" value=\"fixtures/alpha\"><label for=\"ref\">ref</label>"));
    assert!(t.contains("<option value=\"\" selected>main (branch, default)</option>"));
    // The search box is empty; the scope is a chip and hidden fields, and
    // no refs when the URL named none.
    assert_eq!(input_value(&t, "sq"), None);
    assert!(
        t.contains("<span class=\"chip\">in <span class=\"chip-name\" title=\"fixtures/alpha\">fixtures/alpha</span>"),
        "{t}"
    );
    assert!(t.contains("<input type=\"hidden\" name=\"repo\" value=\"fixtures/alpha\">"));
    assert!(!t.contains("name=\"dir\""));
    assert!(!t.contains("name=\"refs\" value=\"refs/heads/main\""));

    // A subdirectory at a named ref.
    let t = s
        .get(
            "/tree?repo=fixtures%2Falpha&ref=feature-x&path=src",
            Some(&a),
            &[],
        )
        .text();
    let rows = entries(&t);
    assert_eq!(rows[0], ("..".to_string(), "dir".to_string()));
    assert!(t.contains("<a href=\"/tree?repo=fixtures%2Falpha&amp;ref=feature-x\" title=\"parent directory\">..</a>"));
    assert!(rows.iter().any(|(n, _)| n == "feature_x.go"));
    assert!(t.contains(
        "href=\"/file?repo=fixtures%2Falpha&amp;ref=feature-x&amp;path=src%2Ffeature_x.go\""
    ));
    // Breadcrumbs under the heading (the root): the directory itself is
    // plain, and the repository is not repeated.
    assert!(t.contains("<p class=\"fh\"><span class=\"crumbs\"><span class=\"leaf\" aria-current=\"page\">src</span></span></p>"), "{t}");
    assert!(t.contains(
        "<a class=\"rh-name\" href=\"/tree?repo=fixtures%2Falpha&amp;ref=feature-x\">alpha</a>"
    ));
    assert!(t.contains("<option value=\"refs/heads/feature-x\" selected>"));
    assert!(t.contains(
        "<span class=\"chip-name\" title=\"fixtures/alpha/src/\">fixtures/alpha/src/</span>"
    ));
    assert!(t.contains("<input type=\"hidden\" name=\"dir\" value=\"src\">"));
    assert!(t.contains("<input type=\"hidden\" name=\"refs\" value=\"refs/heads/feature-x\">"));
}

/// The edge fixture: symlinks and the submodule are shown as what they
/// are and not linked; unsearchable files carry the tool's reason; a path
/// that is not UTF-8 makes the listing visibly incomplete; a directory
/// name with a space round-trips.
#[test]
fn tree_kinds_are_shown_and_never_followed() {
    let s = serve(core(), tokens(), None, |_| {});
    let a = s.sign_in(ALICE);
    let t = s.get("/tree?repo=fixtures%2Fedge", Some(&a), &[]).text();
    let rows = entries(&t);
    let kind = |n: &str| rows.iter().find(|(x, _)| x == n).map(|(_, k)| k.clone());
    assert_eq!(kind("link_to_crlf").as_deref(), Some("symlink"));
    assert_eq!(kind("dangling_link").as_deref(), Some("symlink"));
    assert_eq!(kind("dir with space/").as_deref(), Some("dir"));
    assert!(t.contains("<span class=\"nolink\">link_to_crlf</span>"));
    assert!(
        !hrefs(&t)
            .iter()
            .any(|h| h.contains("link_to_crlf") || h.contains("dangling"))
    );
    assert!(t.contains("href=\"/tree?repo=fixtures%2Fedge&amp;path=dir+with+space\""));
    assert!(
        // R107 (review L3): the reason now has a label.
        t.contains("<strong>Incomplete: files at paths that are not valid UTF-8</strong>"),
        "non-UTF-8 path"
    );
    assert!(t.contains("non_utf8_path"));
    let t = s
        .get("/tree?repo=fixtures%2Fedge&path=vendor", Some(&a), &[])
        .text();
    assert_eq!(
        entries(&t)
            .into_iter()
            .find(|(n, _)| n == "submodule")
            .map(|(_, k)| k),
        Some("submodule".into())
    );
    assert!(t.contains("<span class=\"nolink\">submodule</span>"));
    let t = s.get("/tree?repo=fixtures%2Fedge", Some(&a), &[]).text();
    // A plain file has no kind word; its size has units.
    assert!(
        t.contains(">binary.bin</a></td><td class=\"kind\"></td><td class=\"size\"><span title=\""),
        "{t}"
    );
    assert!(t.contains(" bytes\">") && t.contains(" B</span>"));
    assert!(t.contains("<td class=\"meta\">binary</td>"), "{t}");
}

/// Errors are the tool's: a file path, dot segments, a missing path, a
/// missing repo; status from the code.
#[test]
fn tree_errors() {
    let s = serve(core(), tokens(), None, |_| {});
    let a = s.sign_in(ALICE);
    for (q, status, code) in [
        (
            "repo=fixtures%2Falpha&path=README.md",
            400,
            "not_a_directory",
        ),
        (
            "repo=fixtures%2Falpha&path=src%2F..%2Fsrc",
            400,
            "invalid_path",
        ),
        ("repo=fixtures%2Falpha&path=.", 400, "invalid_path"),
        ("repo=fixtures%2Falpha&path=nope", 404, "unknown_path"),
        ("repo=fixtures%2Fnope", 404, "unknown_repo"),
        ("repo=fixtures%2Falpha&ref=nope", 404, "unknown_ref"),
        ("", 400, "invalid_argument"),
    ] {
        let r = s.get(&format!("/tree?{q}"), Some(&a), &[]);
        let t = r.text();
        assert!(
            t.contains(&format!("error code <code>{code}</code>")),
            "{q}: {t}"
        );
        assert_eq!(r.status, status, "{q}");
    }
    let t = s
        .get("/tree?repo=fixtures%2Falpha&path=README.md", Some(&a), &[])
        .text();
    assert!(
        t.contains("<a href=\"/file?repo=fixtures%2Falpha&amp;path=README.md\">Open as a file</a>")
    );
    // Person-facing words, no tool jargon; the code in technical details.
    assert!(t.contains("This path is a file, not a directory."));
    // Tool jargon stays in the technical details.
    let (plain, tech) = t.split_once("<details class=\"tech\">").unwrap();
    assert!(!plain.contains("read_file"), "{t}");
    assert!(tech.contains("not_a_directory"));
    let t = s
        .get(
            "/tree?repo=fixtures%2Falpha&path=src%2F..%2Fsrc",
            Some(&a),
            &[],
        )
        .text();
    assert!(t.contains("without “.” or “..” segments"), "{t}");
    assert!(t.contains("<details class=\"tech\"><summary>Technical details</summary>"));
    // The error page has the repository header and breadcrumbs.
    assert!(
        t.contains("<h1 class=\"rh\"><span class=\"rh-host\">fixtures</span>"),
        "{t}"
    );
    assert!(t.contains("<span class=\"sep\">/</span>"));
    let t = s.get("/tree", Some(&a), &[]).text();
    assert!(
        !t.split_once("<details class=\"tech\">")
            .unwrap()
            .0
            .contains("missing field"),
        "{t}"
    );
    assert!(t.contains("<a href=\"/repos\">See the repositories you can read</a>"));
    assert!(
        t.contains("<title>Choose a repository · lanternfish</title>"),
        "{t}"
    );
    assert!(t.contains("<h1>Choose a repository</h1>"));
    assert!(!t.contains("<h1>Directory</h1>") && !t.contains("Invalid request"));
}

/// One leading or trailing slash in `path` is a 303 to the canonical
/// address before any tool call; anything else goes to the tool as typed.
#[test]
fn tree_slashes_redirect_once() {
    let s = serve(core(), tokens(), None, |_| {});
    let a = s.sign_in(ALICE);
    for (from, to) in [
        ("path=src%2F", "/tree?repo=fixtures%2Falpha&path=src"),
        ("path=%2Fsrc", "/tree?repo=fixtures%2Falpha&path=src"),
        ("path=%2Fsrc%2F", "/tree?repo=fixtures%2Falpha&path=src"),
        ("path=%2F", "/tree?repo=fixtures%2Falpha"),
    ] {
        let r = s.get(
            &format!("/tree?repo=fixtures%2Falpha&{from}"),
            Some(&a),
            &[],
        );
        assert_eq!(r.status, 303, "{from}");
        assert_eq!(r.header("location"), Some(to), "{from}");
    }
    for p in ["src%2F%2F", "%2F%2Fsrc", "a%2F%2Fb%2F"] {
        let r = s.get(
            &format!("/tree?repo=fixtures%2Falpha&path={p}"),
            Some(&a),
            &[],
        );
        assert_eq!(r.status, 400, "{p}");
        assert!(r.text().contains("error code <code>invalid_path</code>"));
    }
    // Signed out, the redirect is to sign-in first (no tool call either way).
    let r = s.get("/tree?repo=fixtures%2Falpha&path=src%2F", None, &[]);
    assert_eq!(r.status, 303);
    assert!(r.header("location").unwrap().starts_with("/login"));
}

/// A generated corpus: a directory over the entry cap, and a long README.
fn big_corpus() -> &'static (tempfile::TempDir, Arc<dyn IndexSnapshot>) {
    static C: OnceLock<(tempfile::TempDir, Arc<dyn IndexSnapshot>)> = OnceLock::new();
    C.get_or_init(|| {
        let dir = crate::web::dirs::static_tempdir();
        let mut files: corpus::Files = (0..1005)
            .map(|i| {
                let p: &'static str = Box::leak(format!("many/f{i:04}.txt").into_boxed_str());
                (p, format!("{i}\n"))
            })
            .collect();
        let readme: String = (1..=250)
            .map(|i| format!("readme line {i} <b>&\n"))
            .collect();
        files.push(("README.md", readme));
        files.push(("many/sub/x.txt", "x\n".into()));
        let m = corpus::make_corpus(
            dir.path(),
            "t",
            vec![("big/repo", "main", vec![("main", files)])],
        );
        let snap = corpus::build_index(&m, &dir.path().join("idx"));
        (dir, snap)
    })
}

#[test]
fn capped_directory_says_so_and_readme_is_cut_visibly() {
    let s = serve(all_visible_core(&big_corpus().1), tokens(), None, |_| {});
    let a = s.sign_in(ALICE);
    let t = s
        .get("/tree?repo=big%2Frepo&path=many", Some(&a), &[])
        .text();
    let rows = entries(&t);
    assert_eq!(rows.len(), 1 + 1000, "`..` and the tool's 1,000 entries");
    assert!(
        t.contains("<strong>Incomplete: cap</strong></span> · 1000 entries</summary>"),
        "{t}"
    );
    assert!(t.contains("The first 1000 entries by name; this directory has more"));
    // `sub/` sorts after every `f…` name, so the capped prefix has no
    // directory: grouping never pretends to know what was cut.
    assert!(!rows.iter().any(|(n, _)| n == "sub/"));
    let t = s.get("/tree?repo=big%2Frepo", Some(&a), &[]).text();
    assert!(t.contains("<strong>Complete</strong>"));
    assert!(t.contains("Lines 1–200 of 250; <a href=\"/file?repo=big%2Frepo&amp;path=README.md\">open the file</a> for the rest."));
    assert!(t.contains("readme line 200 &lt;b&gt;&amp;\n</pre>"));
    assert!(!t.contains("readme line 201"));
}

// ---------------------------------------------------- search integration

/// The prefix the directory view puts in the search box means exactly
/// "this repo, under this directory", whatever the names hold: checked by
/// compiling it with the tool's own parser, under every `case:` setting.
#[test]
fn search_prefix_is_exact_for_hostile_names() {
    let repos = [
        "fixtures/alpha",
        "h/<b>\"x'&y",
        "a.b/c+d(e)[f]{g}|h^$*?",
        "r@refs/heads/x",
        "é/日本\u{202E}x",
        "x\"y/z",
    ];
    let dirs = [
        "src",
        "d/<i>\"&'",
        "a.b/c+d(e)[f]",
        "dir with space",
        "x\"y\\",
        "é/\u{202E}",
        "(?i)",
    ];
    for repo in repos {
        for dir in dirs {
            for tail in ["needle", "case:no needle", "case:yes needle"] {
                let q = format!("{}{tail}", scope_prefix(repo, dir));
                let p = program(&q);
                let ctx = format!("{repo:?} {dir:?} {tail}");
                assert!(p.occ_passes(repo, &format!("{dir}/x")), "{ctx}");
                assert!(p.occ_passes(repo, &format!("{dir}/x/y")), "{ctx}");
                assert!(!p.occ_passes(repo, &format!("{dir}x/y")), "{ctx}");
                assert!(
                    !p.occ_passes(repo, dir),
                    "{ctx}: the directory itself is not a file in it"
                );
                assert!(!p.occ_passes(repo, &format!("z/{dir}/x")), "{ctx}");
                assert!(
                    !p.occ_passes(&format!("{repo}x"), &format!("{dir}/x")),
                    "{ctx}"
                );
                assert!(
                    !p.occ_passes(&format!("z{repo}"), &format!("{dir}/x")),
                    "{ctx}"
                );
                let up = repo.to_uppercase();
                if up != repo {
                    assert!(!p.occ_passes(&up, &format!("{dir}/x")), "{ctx}: case");
                }
                let dup = dir.to_uppercase();
                if dup != dir {
                    assert!(!p.occ_passes(repo, &format!("{dup}/x")), "{ctx}: case");
                }
            }
            // The repository root: the repo filter alone.
            let p = program(&format!("{}needle", scope_prefix(repo, "")));
            assert!(p.occ_passes(repo, "any/path"));
            assert!(!p.occ_passes(&format!("{repo}/x"), "any/path"));
        }
    }
}

/// A repo id with an `@` (review M1 of lane `rev-query`): the query subset
/// refuses a `repo:` value shaped `name@rev` (D63 item 4), so the scoped
/// search's prefix writes the `@` in a character class. The scoped search
/// from that repo's page is accepted, and it finds that repo only.
#[test]
fn scoped_search_of_a_repo_id_with_an_at_sign() {
    const AT: &str = "team@host/web";
    // Ids that differ only around the `@`.
    const OTHERS: &[&str] = &[
        "teamhost/web",
        "team@@host/web",
        "team.host/web",
        "team[@]host/web",
        "team@host/web2",
        "ateam@host/web",
    ];
    // The prefix compiles, with and without a directory, and is exact.
    assert_eq!(scope_prefix(AT, ""), r#"repo:"(?-i)^team[@]host/web$" "#);
    for dir in ["", "src"] {
        let p = program(&format!("{}needle", scope_prefix(AT, dir)));
        assert!(p.occ_passes(AT, "src/a.go"), "{dir:?}");
        assert!(p.repo_may_pass(AT), "{dir:?}");
        for o in OTHERS {
            assert!(!p.occ_passes(o, "src/a.go"), "{o} {dir:?}");
            assert!(!p.repo_may_pass(o), "{o} {dir:?}");
        }
    }
    // End to end over a corpus that holds them all.
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let files = |tag: &str| vec![("src/a.go", format!("needle {tag}\n"))];
    let mut spec: Vec<corpus::RepoSpec> = vec![(AT, "main", vec![("main", files("wanted"))])];
    for o in OTHERS {
        spec.push((o, "main", vec![("main", files("other"))]));
    }
    let m = corpus::make_corpus(dir.path(), "t", spec);
    let snap = corpus::build_index(&m, &dir.path().join("idx"));
    let s = serve(all_visible_core(&snap), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    // The repo's page offers the scoped search.
    let t = s.get(&format!("/tree?repo={}", enc(AT)), Some(&c), &[]);
    assert_eq!(t.status, 200, "{}", t.text());
    let fields = form_fields(&t.text(), "insearch");
    assert!(
        fields.iter().any(|(n, v)| n == "repo" && v == AT),
        "{fields:?}"
    );
    // Submitted: accepted, and one file, the wanted one.
    for path in [
        format!("/search?q=needle&repo={}", enc(AT)),
        format!("/search?q=needle&repo={}&dir=src", enc(AT)),
    ] {
        let r = s.get(&path, Some(&c), &[]);
        let text = r.text();
        assert_eq!(r.status, 200, "{path}: {text}");
        assert!(
            text.contains("<strong>Complete</strong> · 1 file shown"),
            "{path}: {text}"
        );
        assert!(text.contains("wanted"), "{path}: {text}");
        assert!(!text.contains("needle other"), "{path}: {text}");
    }
    // The control: unscoped, every repo's file is found.
    let all = s.get("/search?q=needle", Some(&c), &[]);
    assert_eq!(all.status, 200);
    assert!(
        all.text()
            .contains(&format!("{} files shown", OTHERS.len() + 1)),
        "{}",
        all.text()
    );
}

/// From a directory page to its search: the form's fields, submitted as a
/// browser would, run a search limited to that directory and ref.
#[test]
fn directory_search_round_trip() {
    let s = serve(core(), tokens(), None, |_| {});
    let a = s.sign_in(ALICE);
    let t = s
        .get(
            "/tree?repo=fixtures%2Falpha&ref=refs%2Fheads%2Fmain&path=src",
            Some(&a),
            &[],
        )
        .text();
    // Submit the form as a browser would: its fields, in order, with the
    // person's words in the empty box.
    let mut fields = form_fields(&t, "insearch");
    for (k, v) in &mut fields {
        if k == "q" {
            *v = "HttpClient".into();
        }
    }
    let qs: Vec<String> = fields
        .iter()
        .map(|(k, v)| format!("{k}={}", enc(v)))
        .collect();
    assert_eq!(
        fields.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
        ["q", "repo", "dir", "refs"]
    );
    let url = format!("/search?{}", qs.join("&"));
    let r = s.get(&url, Some(&a), &[]);
    assert_eq!(r.status, 200, "{}", r.text());
    let t = r.text();
    // The scope is shown readably, the query sent in small print, and the
    // box holds only the person's words.
    assert!(t.contains("<p class=\"scopeline\">Searching in <a href=\"/tree?repo=fixtures%2Falpha&amp;path=src\">fixtures/alpha/src/</a>"), "{t}");
    assert!(t.contains("<p class=\"meta sent\">Query sent: <code>"));
    assert_eq!(input_value(&t, "q").as_deref(), Some("HttpClient"));
    assert!(t.contains(
        "<span class=\"chip-name\" title=\"fixtures/alpha/src/\">fixtures/alpha/src/</span>"
    ));
    let files: BTreeSet<String> = html_tokens(&t)
        .windows(2)
        .filter_map(|w| match (&w[0], &w[1]) {
            (Tok::Open(n, a), Tok::Text(x))
                if n == "span" && a.iter().any(|(k, v)| k == "class" && v == "path") =>
            {
                Some(unescape(x))
            }
            _ => None,
        })
        .collect();
    assert!(!files.is_empty());
    assert!(files.iter().all(|f| f.starts_with("src/")), "{files:?}");
    assert!(!t.contains("fixtures/vendorer"));
}

/// Search results link each repo to its root and each file's directory to
/// its view, at the row's ref; the file view's header links every
/// directory of the path.
#[test]
fn search_and_file_pages_link_to_browse() {
    let s = serve(core(), tokens(), None, |_| {});
    let a = s.sign_in(ALICE);
    let t = s
        .get(
            "/search?q=featureXHandler&refs=refs%2Fheads%2Ffeature-x",
            Some(&a),
            &[],
        )
        .text();
    assert!(t.contains("<a class=\"repo\" href=\"/tree?repo=fixtures%2Falpha&amp;ref=refs%2Fheads%2Ffeature-x\">fixtures/alpha</a>"), "{t}");
    assert!(t.contains("<a class=\"dirlink\" href=\"/tree?repo=fixtures%2Falpha&amp;ref=refs%2Fheads%2Ffeature-x&amp;path=src\">browse directory</a>"));
    let t = s
        .get("/search?q=select%3Arepo+HttpClient", Some(&a), &[])
        .text();
    assert!(t.contains("<td><a href=\"/tree?repo=fixtures%2Falpha&amp;ref=refs%2Fheads%2Fmain\">fixtures/alpha</a></td>"));
    let t = s
        .get(
            "/file?repo=fixtures%2Falpha&ref=feature-x&path=src%2Ffeature_x.go",
            Some(&a),
            &[],
        )
        .text();
    assert!(t.contains("<h1 class=\"fh\"><span class=\"crumbs\"><a class=\"repo\" href=\"/tree?repo=fixtures%2Falpha&amp;ref=feature-x\">fixtures/alpha</a><span class=\"sep\">/</span><a href=\"/tree?repo=fixtures%2Falpha&amp;ref=feature-x&amp;path=src\">src</a><span class=\"sep\">/</span><span class=\"path\" aria-current=\"page\">feature_x.go</span></span></h1>"), "{t}");
    // A commit-pinned view's directories name the ref it shows.
    let main = &fixture()
        .manifest
        .repo("fixtures/alpha")
        .unwrap()
        .refs
        .iter()
        .find(|r| r.name == "refs/heads/main")
        .unwrap()
        .commit;
    let t = s
        .get(
            &format!("/file?repo=fixtures%2Falpha&ref=main&path=src%2Fmain.go&at={main}"),
            Some(&a),
            &[],
        )
        .text();
    let pinned = format!(
        "/tree?repo=fixtures%2Falpha&amp;ref=refs%2Fheads%2Fmain&amp;path=src&amp;at={main}"
    );
    assert!(t.contains(&format!("<a href=\"{pinned}\">src</a>")), "{t}");
    // The directory page at that commit says it shows it; at another
    // commit it says it shows the tip instead.
    let t = s.get(&pinned.replace("&amp;", "&"), Some(&a), &[]).text();
    assert!(
        t.contains("the commit this link was pinned to; files open at it too"),
        "{t}"
    );
    // Its files open pinned to it, as a permalink.
    assert!(t.contains(&format!("href=\"/file?repo=fixtures%2Falpha&amp;ref=refs%2Fheads%2Fmain&amp;path=src%2Fmain.go&amp;at={main}\"")), "{t}");
    let other = "0".repeat(40);
    let r = s.get(
        &format!("/tree?repo=fixtures%2Falpha&ref=refs%2Fheads%2Fmain&path=src&at={other}"),
        Some(&a),
        &[],
    );
    assert_eq!(r.status, 200);
    let t = r.text();
    assert!(t.contains(&format!("Showing the current tip <span class=\"commit\">{}</span>, not the commit this link was pinned to (<span class=\"commit\">000000000000</span>). Directories are listed at a branch or tag tip only, and files opened from here show that tip too.", &main[..12])), "{t}");
    // Directory links keep the pin; one link drops it.
    assert!(t.contains(&format!("<a href=\"/tree?repo=fixtures%2Falpha&amp;ref=refs%2Fheads%2Fmain&amp;at={other}\" title=\"parent directory\">..</a>")), "{t}");
    assert!(t.contains("<a href=\"/tree?repo=fixtures%2Falpha&amp;ref=refs%2Fheads%2Fmain&amp;path=src\">Drop the pin</a>"));
    // A bad pin is refused before any call.
    let r = s.get("/tree?repo=fixtures%2Falpha&at=xyz", Some(&a), &[]);
    assert_eq!(r.status, 400);
    assert!(r.text().contains("error code <code>invalid_commit</code>"));
}

// --------------------------------------------------------- hostile names

/// Repo id (host segment included), branch, directory, file and README
/// content, hostile or benign with the same structure.
fn hostile_spec(hostile: bool) -> Vec<corpus::RepoSpec> {
    let pick = |h: &str, b: &str| -> &'static str {
        Box::leak((if hostile { h } else { b }).to_string().into_boxed_str())
    };
    let repo = pick("<h>\"'&/<b>\"x'&y", "hhhhhhhh/bbbbbbbbb");
    let branch = pick("x<\"'&>", "xxxxxx");
    let file = pick("<d>\"'&/<f>\"'&.go", "dddddd/ffffffff.go");
    let readme = if hostile {
        "<script>alert('x')</script> & \"q\" \u{202E}rtl\n"
    } else {
        "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx xx xxxxx xxxxxxxx\n"
    };
    let files = vec![
        (file, "needle\n".to_string()),
        ("README.md", readme.to_string()),
    ];
    vec![(repo, "main", vec![("main", files.clone()), (branch, files)])]
}

#[test]
fn hostile_browse_pages_cannot_add_markup() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let mut pages: Vec<Vec<(String, String)>> = Vec::new();
    for hostile in [true, false] {
        let root = dir.path().join(if hostile { "h" } else { "b" });
        std::fs::create_dir_all(&root).unwrap();
        let spec = hostile_spec(hostile);
        let m = corpus::make_corpus(&root, "t", spec.clone());
        let snap = corpus::build_index(&m, &root.join("idx"));
        let s = serve(all_visible_core(&snap), tokens(), None, |_| {});
        let c = s.sign_in(ALICE);
        let repo = &m.repos[0].repo_id;
        let branch = &m.repos[0]
            .refs
            .iter()
            .find(|r| !r.name.ends_with("/main"))
            .unwrap()
            .name;
        let d = spec[0].2[0].1[0].0.split_once('/').unwrap().0;
        let host = repo.split_once('/').unwrap().0;
        let qs = [
            "/repos".to_string(),
            format!("/repos?host={}", enc(host)),
            format!("/repos?q={}&after={}", enc(&repo[..3]), enc(&repo[..2])),
            format!("/tree?repo={}", enc(repo)),
            format!(
                "/tree?repo={}&ref={}&path={}",
                enc(repo),
                enc(branch),
                enc(d)
            ),
            format!(
                "/tree?repo={}&ref={}&path={}",
                enc(repo),
                enc(branch),
                enc(spec[0].2[0].1[0].0)
            ),
            format!(
                "/file?repo={}&ref={}&path={}",
                enc(repo),
                enc(branch),
                enc(spec[0].2[0].1[0].0)
            ),
            // Reflected hostile strings that name nothing.
            format!(
                "/tree?repo={}&ref={}&path={}",
                enc(repo),
                enc(if hostile { "<x>" } else { "xxx" }),
                enc(if hostile { "<p>\"'&" } else { "pppppp" })
            ),
        ];
        let mut got = Vec::new();
        for q in &qs {
            let r = s.get(q, Some(&c), &[]);
            let t = r.text();
            for u in urls(&t) {
                assert!(same_origin(&u), "{q}: {u}");
            }
            got.push((q.clone(), format!("{} {}", r.status, t)));
        }
        if hostile {
            let all: String = got.iter().map(|(_, t)| t.as_str()).collect();
            assert!(all.contains("&lt;b&gt;&quot;x&#39;&amp;y"));
            assert!(all.contains("&lt;h&gt;&quot;&#39;&amp;"));
            assert!(all.contains("&lt;d&gt;&quot;&#39;&amp;"));
            assert!(all.contains("&lt;f&gt;&quot;&#39;&amp;.go"));
            assert!(all.contains("&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt;"));
            assert!(all.contains("<span class=\"ph\">U+202E</span>rtl"));
            assert!(!all.contains('\u{202E}'), "no raw bidi control in any page");
        }
        pages.push(got);
    }
    for ((qh, h), (_, b)) in pages[0].iter().zip(&pages[1]) {
        let strip = |s: &str| {
            let (st, body) = s.split_once(' ').unwrap();
            (
                st.to_string(),
                skeleton(&body.replace("<span class=\"ph\">U+202E</span>", "")),
            )
        };
        assert_eq!(strip(h), strip(b), "{qh}: content changed the page's tags");
    }
}

/// The search form's prefilled value submits the real names (hostile
/// characters as character references, never as markup).
#[test]
fn hostile_search_form_submits_the_real_filter() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let spec = hostile_spec(true);
    let m = corpus::make_corpus(dir.path(), "t", spec.clone());
    let snap = corpus::build_index(&m, &dir.path().join("idx"));
    let s = serve(all_visible_core(&snap), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let repo = &m.repos[0].repo_id;
    let d = spec[0].2[0].1[0].0.split_once('/').unwrap().0;
    let t = s
        .get(
            &format!("/tree?repo={}&path={}", enc(repo), enc(d)),
            Some(&c),
            &[],
        )
        .text();
    let fields = form_fields(&t, "insearch");
    let get = |k: &str| fields.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    assert_eq!(get("repo").as_deref(), Some(repo.as_str()));
    assert_eq!(get("dir").as_deref(), Some(d));
    let r = s.get(
        &format!("/search?q=needle&repo={}&dir={}", enc(repo), enc(d)),
        Some(&c),
        &[],
    );
    assert!(r.text().contains("Query sent"));
    assert_eq!(r.status, 200, "{}", r.text());
    assert!(
        r.text()
            .contains("<strong>Complete</strong> · 1 file shown"),
        "{}",
        r.text()
    );
}

// ------------------------------------------------------------- leak checks

/// bob cannot read `fixtures/alpha-fork` or alpha's `feature-x`. Each
/// probe for an unreadable thing must equal the probe for a nonexistent
/// one of the same spelling length, byte for byte after the name swap;
/// alice (who can read both) is the positive control. This fails if a
/// page, status, count or link derived anything from the unreadable repo
/// or ref.
#[test]
fn unreadable_equals_nonexistent() {
    let s = serve(core(), tokens(), None, |_| {});
    let (a, b) = (s.sign_in(ALICE), s.sign_in(BOB));
    let pairs: [(&str, &str, &str, &str); 6] = [
        // (unreadable url, nonexistent url, unreadable name, absent name)
        (
            "/tree?repo=fixtures%2Falpha-fork",
            "/tree?repo=fixtures%2Falpha-fxrk",
            "alpha-fork",
            "alpha-fxrk",
        ),
        (
            "/tree?repo=fixtures%2Falpha-fork&path=src",
            "/tree?repo=fixtures%2Falpha-fxrk&path=src",
            "alpha-fork",
            "alpha-fxrk",
        ),
        (
            "/tree?repo=fixtures%2Falpha&ref=feature-x",
            "/tree?repo=fixtures%2Falpha&ref=feature-q",
            "feature-x",
            "feature-q",
        ),
        (
            "/tree?repo=fixtures%2Falpha&ref=refs%2Fheads%2Ffeature-x&path=src",
            "/tree?repo=fixtures%2Falpha&ref=refs%2Fheads%2Ffeature-q&path=src",
            "feature-x",
            "feature-q",
        ),
        // A cursor naming the unreadable repo, and one naming an absent
        // repo in the same place in byte order.
        (
            "/repos?after=fixtures%2Falpha-fork",
            "/repos?after=fixtures%2Falpha-forj",
            "alpha-fork",
            "alpha-forj",
        ),
        (
            "/repos?q=alpha-fork",
            "/repos?q=alpha-fxrk",
            "alpha-fork",
            "alpha-fxrk",
        ),
    ];
    for (hidden, absent, hn, an) in pairs {
        let h = s.get(hidden, Some(&b), &[]);
        let n = s.get(absent, Some(&b), &[]);
        assert_eq!(h.status, n.status, "{hidden}");
        assert_eq!(
            mask_csrf(&h.text()).replace(hn, an),
            mask_csrf(&n.text()),
            "{hidden} vs {absent}"
        );
        // Positive control: alice can tell them apart.
        let ha = s.get(hidden, Some(&a), &[]);
        let na = s.get(absent, Some(&a), &[]);
        assert_ne!(
            mask_csrf(&ha.text()).replace(hn, an),
            mask_csrf(&na.text()),
            "control {hidden}"
        );
    }
    // The ref switcher and the repository list never name what bob cannot
    // read.
    for u in [
        "/tree?repo=fixtures%2Falpha",
        "/tree?repo=fixtures%2Falpha&path=src",
        "/repos",
        "/repos?q=alpha",
    ] {
        let t = s.get(u, Some(&b), &[]).text();
        assert!(!t.contains("feature-x") && !t.contains("alpha-fork"), "{u}");
    }
}

/// A principal who can read nothing gets the same repository list as one
/// on a server where nothing exists.
#[test]
fn empty_list_is_the_same_whether_nothing_exists_or_nothing_is_readable() {
    let nothing = Arc::new(
        RefSetVisibility::from_json_str(r#"{"principals": {}}"#, ManualClock::fixed().now())
            .unwrap(),
    );
    let public = "http://127.0.0.1:11";
    let a = serve(
        core_with(&fixture().snap, nothing),
        tokens(),
        Some(public),
        |_| {},
    );
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let m = corpus::make_corpus(dir.path(), "t", vec![]);
    let snap = corpus::build_index(&m, &dir.path().join("idx"));
    let r = serve(all_visible_core(&snap), tokens(), Some(public), |_| {});
    let (ca, cr) = (a.sign_in(ALICE), r.sign_in(ALICE));
    for u in [
        "/repos",
        "/repos?q=alpha",
        "/repos?after=fixtures%2Falpha",
        "/tree?repo=fixtures%2Falpha",
    ] {
        let pa = a.get(u, Some(&ca), &[]);
        let pr = r.get(u, Some(&cr), &[]);
        assert_eq!(pa.status, pr.status, "{u}");
        assert_eq!(mask_csrf(&pa.text()), mask_csrf(&pr.text()), "{u}");
    }
    assert!(
        a.get("/repos", Some(&ca), &[])
            .text()
            .contains("No repositories.")
    );
}

/// Which refs of the paging corpus the A-versus-R test lets the target
/// read: every third `p/` repo is hidden, every `q/` repo's default branch
/// is hidden, and every fifth `q/` repo is hidden whole.
fn paging_keep(id: &str, rf: &str) -> bool {
    let n: u32 = id[id.len() - 3..].parse().unwrap();
    if id.starts_with("p/") {
        n % 3 != 0
    } else {
        rf != "refs/heads/main" && n % 5 != 0
    }
}

/// The A-versus-R oracle at the paging boundaries: over 390 repos, with
/// hidden repos in the gaps around every cap boundary, walking Next on A
/// (full index plus rules) and on R (an index of only what the target
/// may read) gives byte-identical pages, and the walk reaches every
/// readable repo. Fails if a hidden repo moves a boundary, a cursor, a
/// count or the honesty panel.
#[test]
fn repo_list_paging_equals_the_oracle() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    // 213 readable p/ repos (over the 200-name cap) and 56 readable q/
    // repos without a readable default (over the 50-entry skipped cap).
    let ids: Vec<String> = (0..320)
        .map(|i| format!("p/r{i:03}"))
        .chain((0..70).map(|i| format!("q/r{i:03}")))
        .collect();
    let specs: Vec<corpus::RepoSpec> = ids
        .iter()
        .map(|id| {
            let id: &'static str = Box::leak(id.clone().into_boxed_str());
            let mut b: Vec<corpus::Branch> = vec![("main", vec![("a.txt", "x\n".to_string())])];
            if id.starts_with("q/") {
                b.push(("side", vec![("b.txt", "y\n".to_string())]));
            }
            (id, "main", b)
        })
        .collect();
    let m = corpus::make_corpus(dir.path(), "t", specs);
    let snap = corpus::build_index(&m, &dir.path().join("idx"));
    // R: only the readable refs (unvalidated, as leak.rs does: a repo
    // whose default branch is hidden keeps naming it).
    let mut rm = m.clone();
    for repo in &mut rm.repos {
        let id = repo.repo_id.clone();
        repo.refs.retain(|rf| paging_keep(&id, &rf.name));
    }
    rm.repos.retain(|repo| !repo.refs.is_empty());
    let rsnap = corpus::build_index(&rm, &dir.path().join("ridx"));
    let mut rules: Vec<String> = vec!["p/*".into(), "q/*".into()];
    for r in &m.repos {
        for rf in &r.refs {
            if !paging_keep(&r.repo_id, &rf.name) {
                rules.push(format!("!{}@{}", r.repo_id, rf.name));
            }
        }
    }
    let r: Vec<&str> = rules.iter().map(String::as_str).collect();
    let vis =
        RefSetVisibility::from_rules([("alice", &r[..])], ManualClock::fixed().now()).unwrap();
    let public = "http://127.0.0.1:13";
    let a = serve(
        core_with(&snap, Arc::new(vis)),
        tokens(),
        Some(public),
        |_| {},
    );
    let o = serve(all_visible_core(&rsnap), tokens(), Some(public), |_| {});
    let (ca, co) = (a.sign_in(ALICE), o.sign_in(ALICE));
    let mut seen: Vec<String> = Vec::new();
    for start in ["/repos", "/repos?host=q", "/repos?q=r0"] {
        let mut url = start.to_string();
        let mut pages = 0;
        loop {
            let pa = a.get(&url, Some(&ca), &[]);
            let po = o.get(&url, Some(&co), &[]);
            assert_eq!(pa.status, po.status, "{url}");
            let (ta, to) = (mask_csrf(&pa.text()), mask_csrf(&po.text()));
            assert!(ta == to, "{url}: A and R differ\nA: {ta}\nR: {to}");
            if start == "/repos" {
                seen.extend(listed(&ta));
            }
            pages += 1;
            assert!(pages < 10, "{url}");
            match hrefs(&ta)
                .into_iter()
                .find(|h| h.starts_with("/repos?") && h.contains("after="))
            {
                Some(n) => url = n,
                None => break,
            }
        }
        if start == "/repos" {
            assert!(pages >= 2, "the walk crossed a cap boundary");
        }
    }
    let readable: Vec<String> = rm.repos.iter().map(|r| r.repo_id.clone()).collect();
    assert_eq!(seen, readable, "every readable repo once, in order");
}

/// The new routes log one line per tool call, all under the UI transport:
/// nothing (the README, the refs) bypasses the tool layer.
#[test]
fn browse_pages_log_one_line_per_call() {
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
    let c = s.sign_in(ALICE);
    let calls = |s: &Srv, u: &str| -> Vec<(String, String)> {
        let before = std::fs::read_to_string(&path)
            .unwrap_or_default()
            .lines()
            .count();
        assert_eq!(s.get(u, Some(&c), &[]).status, 200, "{u}");
        std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .skip(before)
            .map(|l| {
                let v: Value = serde_json::from_str(l).unwrap();
                (
                    v["transport"].as_str().unwrap().to_string(),
                    v["tool"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    };
    let p = |v: &[&str]| -> Vec<(String, String)> {
        v.iter()
            .map(|t| ("ui".to_string(), t.to_string()))
            .collect()
    };
    assert_eq!(
        calls(&s, "/tree?repo=fixtures%2Falpha"),
        p(&["list_tree", "list_refs", "read_file"])
    );
    assert_eq!(
        calls(&s, "/tree?repo=fixtures%2Falpha&path=src"),
        p(&["list_tree", "list_refs"])
    );
    assert_eq!(calls(&s, "/repos"), p(&["list_repos"]));
}

/// `at` (LOW-4) changes nothing but the pin note and the `at` it carries
/// on directory links; for bob, a pin at the tip of a ref he cannot read
/// gives the page a pin at any other non-matching commit gives. alice's
/// pin at the shown commit is the positive control.
#[test]
fn a_pin_changes_only_its_note() {
    let s = serve(core(), tokens(), None, |_| {});
    let (a, b) = (s.sign_in(ALICE), s.sign_in(BOB));
    let commit = |rf: &str| {
        fixture()
            .manifest
            .repo("fixtures/alpha")
            .unwrap()
            .refs
            .iter()
            .find(|r| r.name == rf)
            .unwrap()
            .commit
            .clone()
    };
    let hidden = commit("refs/heads/feature-x");
    let main = commit("refs/heads/main");
    let other = "0123456789abcdef0123456789abcdef01234567".to_string();
    assert_ne!(hidden, main);
    let base = "/tree?repo=fixtures%2Falpha&path=src";
    let page =
        |c: &str, at: &str| mask_csrf(&s.get(&format!("{base}&at={at}"), Some(c), &[]).text());
    let swap = |t: &str, from: &str| t.replace(from, &other).replace(&from[..12], &other[..12]);
    // Hidden tip versus an absent commit, for bob.
    assert_eq!(swap(&page(&b, &hidden), &hidden), page(&b, &other));
    // Without the note and the carried pin, the page is the unpinned one.
    let unpinned = mask_csrf(&s.get(base, Some(&b), &[]).text());
    let t = page(&b, &other);
    let start = t
        .find("<p class=\"warn\" role=\"status\">Showing the current tip")
        .unwrap();
    let end = start + t[start..].find("</p>").unwrap() + 4;
    let stripped = format!("{}{}", &t[..start], &t[end..]).replace(&format!("&amp;at={other}"), "");
    assert_eq!(stripped, unpinned);
    // Positive control: a pin at the shown commit reads differently.
    let t = page(&a, &main);
    assert!(t.contains("the commit this link was pinned to; files open at it too"));
    assert_ne!(swap(&t, &main), page(&a, &other));
}

/// The switcher offers the default branch as "no ref", and an empty `ref`
/// is a 303 to the address without it, so the default view has one URL.
/// A named ref keeps its meaning.
#[test]
fn switching_to_the_default_gives_the_default_url() {
    let s = serve(core(), tokens(), None, |_| {});
    let a = s.sign_in(ALICE);
    let t = s
        .get(
            "/tree?repo=fixtures%2Falpha&ref=feature-x&path=src",
            Some(&a),
            &[],
        )
        .text();
    assert!(
        t.contains("<option value=\"\">main (branch, default)</option>"),
        "{t}"
    );
    for (u, to) in [
        (
            "/tree?repo=fixtures%2Falpha&ref=&path=src",
            "/tree?repo=fixtures%2Falpha&path=src",
        ),
        (
            "/file?repo=fixtures%2Falpha&path=README.md&ref=",
            "/file?repo=fixtures%2Falpha&path=README.md",
        ),
    ] {
        let r = s.get(u, Some(&a), &[]);
        assert_eq!(r.status, 303, "{u}");
        assert_eq!(r.header("location"), Some(to), "{u}");
    }
    let r = s.get(
        "/tree?repo=fixtures%2Falpha&ref=refs%2Fheads%2Fmain",
        Some(&a),
        &[],
    );
    assert_eq!(r.status, 200);
    assert!(
        r.text()
            .contains("<option value=\"\" selected>main (branch, default)</option>")
    );
}

/// The notes column is there only when a row has a note; a symlink row
/// names its kind once (`list_tree` gives no target, so none is shown).
#[test]
fn notes_column_only_when_needed() {
    let s = serve(core(), tokens(), None, |_| {});
    let a = s.sign_in(ALICE);
    let t = s
        .get("/tree?repo=fixtures%2Falpha&path=src", Some(&a), &[])
        .text();
    assert!(!t.contains(">notes</th>"), "{t}");
    let t = s.get("/tree?repo=fixtures%2Fedge", Some(&a), &[]).text();
    assert!(t.contains(">notes</th>"));
    let row = t
        .split("<span class=\"nolink\">link_to_crlf</span>")
        .nth(1)
        .unwrap();
    let row = &row[..row.find("</tr>").unwrap()];
    assert_eq!(row.matches("symlink").count(), 1, "{row}");
    assert!(t.contains("<th scope=\"col\" class=\"size\">size</th>"));
}

/// Without JavaScript every page works: navigation is links and GET
/// forms, and no page has an inline handler. The keyboard script selects
/// list rows too (`tr.r`); it has no runner here.
#[test]
fn pages_work_without_javascript() {
    let s = serve(core(), tokens(), None, |_| {});
    let a = s.sign_in(ALICE);
    for u in [
        "/repos",
        "/tree?repo=fixtures%2Falpha",
        "/tree?repo=fixtures%2Falpha&path=src",
        "/search?q=func&repo=fixtures%2Falpha&dir=src",
    ] {
        let t = s.get(u, Some(&a), &[]).text();
        for tok in html_tokens(&t) {
            if let Tok::Open(n, attrs) = tok {
                assert!(
                    !attrs.iter().any(|(k, _)| k.starts_with("on")),
                    "{u}: inline handler"
                );
                if n == "form" {
                    let m = attrs
                        .iter()
                        .find(|(k, _)| k == "method")
                        .map(|(_, v)| v.as_str());
                    let act = attrs
                        .iter()
                        .find(|(k, _)| k == "action")
                        .map(|(_, v)| v.as_str());
                    assert!(m == Some("get") || act == Some("/logout"), "{u}: {attrs:?}");
                }
            }
        }
    }
    let js = include_str!("../src/web/assets/app.js");
    assert!(js.contains("\".g, tr.r\""));
    assert!(js.contains("getClientRects"));
}
