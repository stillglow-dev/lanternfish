//! The search page (design `web-ui.md` §4.1, §4.4; test plan items 17,
//! 18, 19 (rows) and 27), in process on `127.0.0.1:0` over the fixtures.

#[path = "support/web.rs"]
mod web;

use lanternfish_server::admission::CancelToken;
use lanternfish_server::error::ErrorCode;
use lanternfish_server::principal::Principal;
use lanternfish_server::tools;
use lanternfish_server::web::asset_paths;
use lanternfish_server::web::search::{Outcome, render, search_args};
use lanternfish_server::web::url::{SearchParams, decode_query};
use lanternfish_server::web::view::{ENVELOPE_KEYS, status_of};
use serde_json::{Value, json};
use web::*;

fn params(q: &str) -> SearchParams {
    SearchParams::from_pairs(&decode_query(q).unwrap())
}

/// The groups of a page: `(repo, full ref, path, [(line, text)])`.
type Group = (String, String, String, Vec<(u64, String)>);

fn page_groups(html: &str) -> Vec<Group> {
    let mut out: Vec<Group> = Vec::new();
    let toks = html_tokens(html);
    let mut i = 0;
    let class = |a: &[(String, String)]| {
        a.iter()
            .find(|(k, _)| k == "class")
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    let text_at = |j: usize| match toks.get(j) {
        Some(Tok::Text(t)) => unescape(t),
        _ => String::new(),
    };
    let mut line: Option<u64> = None;
    while i < toks.len() {
        match &toks[i] {
            Tok::Open(n, a) if n == "li" && class(a) == "g" => {
                out.push(Default::default());
            }
            // The repo is a link to its directory view since v2 (§15.2).
            Tok::Open(n, a) if (n == "a" || n == "span") && class(a) == "repo" => {
                out.last_mut().unwrap().0 = text_at(i + 1);
            }
            Tok::Open(n, a) if n == "span" && class(a) == "ref" => {
                let t = a.iter().find(|(k, _)| k == "title").unwrap();
                out.last_mut().unwrap().1 = t.1.clone();
            }
            Tok::Open(n, a) if n == "span" && class(a) == "path" => {
                out.last_mut().unwrap().2 = text_at(i + 1);
            }
            Tok::Open(n, _) if n == "th" && !out.is_empty() => {
                // `<th><a href=…>n</a></th>`
                line = text_at(i + 2).parse().ok();
            }
            Tok::Open(n, _) if n == "code" => {
                // The line text: text tokens and placeholders until </code>.
                let mut s = String::new();
                let mut j = i + 1;
                while !matches!(&toks[j], Tok::Close(c) if c == "code") {
                    match &toks[j] {
                        Tok::Text(t) => s.push_str(&unescape(t)),
                        Tok::Open(_, a) if class(a) == "ph" => {
                            let code = text_at(j + 1);
                            let cp =
                                u32::from_str_radix(code.trim_start_matches("U+"), 16).unwrap();
                            s.push(char::from_u32(cp).unwrap());
                            j += 2; // the text and </span>
                        }
                        _ => {}
                    }
                    j += 1;
                }
                if let Some(n) = line.take() {
                    out.last_mut().unwrap().3.push((n, s));
                }
                i = j;
            }
            _ => {}
        }
        i += 1;
    }
    out
}

/// The tool's groups as the page shows them: one trailing `\r` per line
/// dropped (CRLF display, web UI LOW B2); the tool
/// output itself keeps it.
fn json_groups(v: &Value) -> Vec<Group> {
    v["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["repo"].as_str().unwrap().to_string(),
                r["ref"].as_str().unwrap().to_string(),
                r["path"].as_str().unwrap().to_string(),
                // Matched and context lines, merged in line order (§16.2).
                {
                    let mut ls: Vec<(u64, String)> = r["lines"]
                        .as_array()
                        .into_iter()
                        .chain(r["context"].as_array())
                        .flatten()
                        .map(|l| {
                            let t = l[1].as_str().unwrap();
                            (
                                l[0].as_u64().unwrap(),
                                t.strip_suffix('\r').unwrap_or(t).to_string(),
                            )
                        })
                        .collect();
                    ls.sort_by_key(|l| l.0);
                    ls
                },
            )
        })
        .collect()
}

#[test]
fn page_rows_equal_the_tool_json() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let core = core();
    let golden: Value =
        serde_json::from_str(include_str!("../../../fixtures/golden.json")).unwrap();
    let mut qs: Vec<String> = Vec::new();
    for g in golden.as_array().unwrap() {
        let q = &g["query"];
        let p = q["pattern"].as_str().unwrap();
        let term = if q["is_regex"].as_bool().unwrap() {
            p.to_string()
        } else {
            regex::escape(p)
        };
        let case = if q["case_sensitive"].as_bool().unwrap() {
            "yes"
        } else {
            "no"
        };
        let quoted = format!("\"{}\"", term.replace('\\', "\\\\").replace('"', "\\\""));
        qs.push(format!("case:{case} {quoted}"));
    }
    qs.extend(["HttpClient", "func", "select:file HttpClient", "e"].map(String::from));
    let mut nonempty = 0;
    for q in &qs {
        for extra in [
            "&refs=refs%2F**",
            "",
            "&lpf=all&refs=refs%2F**",
            "&k=2",
            "&ctx=0",
            "&ctx=5&lpf=1",
        ] {
            let url = format!("/search?q={}{extra}", enc(q));
            let r = s.get(&url, Some(&c), &[]);
            let args = search_args(&params(url.split_once('?').unwrap().1)).unwrap();
            // The page's own call: an agent's is fitted to one page of its
            // client (`page::PAGE_BYTES`), the web UI's is not.
            let want = tools::call_as(
                &core,
                &Principal::user("alice"),
                "search_code",
                &args,
                CancelToken::new(),
                true,
            );
            match want {
                Ok(o) => {
                    assert_eq!(r.status, 200, "{url}\n{}", r.text());
                    let page = page_groups(&r.text());
                    assert_eq!(page, json_groups(&o.structured), "{url}");
                    nonempty += usize::from(!page.is_empty());
                }
                Err(e) => {
                    assert_eq!(r.status, status_of(e.code), "{url}");
                    assert!(
                        r.text()
                            .contains(&format!("error code <code>{}</code>", e.code.as_str()))
                    );
                }
            }
        }
    }
    assert!(nonempty > 40, "the battery must find things ({nonempty})");
}

/// The `<mark>` texts of a page, in order.
fn marks(html: &str) -> Vec<String> {
    let toks = html_tokens(html);
    let mut out = Vec::new();
    let mut cur: Option<String> = None;
    for t in &toks {
        match t {
            Tok::Open(n, _) if n == "mark" => cur = Some(String::new()),
            Tok::Close(n) if n == "mark" => out.push(cur.take().unwrap()),
            Tok::Text(x) => {
                if let Some(c) = cur.as_mut() {
                    c.push_str(&unescape(x));
                }
            }
            _ => {}
        }
    }
    out
}

#[test]
fn marks_lie_in_the_text_and_cover_real_matches() {
    use lanternfish_server::search_code::{SearchCodeArgs, compile};
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let mut total = 0;
    for q in [
        "HttpClient",
        "case:yes HttpClient -NewHttpClient",
        "func or retries",
        "\"New.*Client\"",
        "case:no httpclient",
        "e",
        "select:file HttpClient",
    ] {
        let url = format!("/search?q={}&refs=refs%2F**&lpf=all", enc(q));
        let t = s.get(&url, Some(&c), &[]).text();
        let ms = marks(&t);
        let args = search_args(&params(url.split_once('?').unwrap().1)).unwrap();
        let sa: SearchCodeArgs = serde_json::from_value(args).unwrap();
        let prog = compile(&sa).unwrap().program;
        // Independent regexes for the positive atoms.
        let rxs: Vec<regex::bytes::Regex> = prog
            .atoms()
            .iter()
            .enumerate()
            .filter(|(i, _)| prog.is_positive(*i))
            .map(|(_, a)| regex::bytes::Regex::new(&a.effective_regex()).unwrap())
            .collect();
        for m in &ms {
            assert!(!m.is_empty(), "{q}: empty mark");
            assert!(
                rxs.iter().any(|rx| rx.is_match(m.as_bytes())),
                "{q}: mark {m:?} covers no match of a positive atom"
            );
        }
        if q.starts_with("select:") {
            assert!(ms.is_empty(), "no lines, no marks");
        }
        // A negated atom is never marked.
        if q.contains("-NewHttpClient") {
            assert!(ms.iter().all(|m| !m.contains("NewHttpClient")), "{ms:?}");
        }
        total += ms.len();
    }
    assert!(total > 20, "{total} marks");
}

#[test]
fn select_modes_and_blank_refs_with_ui_defaults() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let files = s.get("/search?q=select%3Afile+HttpClient", Some(&c), &[]);
    assert_eq!(files.status, 200, "{}", files.text());
    assert!(files.text().contains("<li class=\"g\""));
    assert!(
        !files.text().contains("<table class=\"code\""),
        "files mode: no lines"
    );
    let repos = s.get("/search?q=select%3Arepo+e", Some(&c), &[]);
    assert_eq!(repos.status, 200, "{}", repos.text());
    assert!(repos.text().contains("<table class=\"counts\""));
    let plain = s.get("/search?q=HttpClient", Some(&c), &[]);
    assert_eq!(plain.status, 200);
    assert!(plain.text().contains("<table class=\"code\""));
    // A blank refs box is the default-branch search.
    let blank = s.get("/search?q=HttpClient&refs=&k=&lpf=", Some(&c), &[]);
    assert_eq!(mask_csrf(&blank.text()), mask_csrf(&plain.text()));
    // A user-typed lpf with select:file is passed, and the tool refuses it.
    let bad = s.get("/search?q=select%3Afile+HttpClient&lpf=3", Some(&c), &[]);
    assert_eq!(bad.status, 400);
    let t = bad.text();
    assert!(t.contains("error code <code>invalid_query</code>"), "{t}");
    assert!(t.contains("lines_per_file does not apply to files"));
    // And a user-typed k with select:repo.
    let bad = s.get("/search?q=select%3Arepo+e&k=5", Some(&c), &[]);
    assert_eq!(bad.status, 400);
    assert!(bad.text().contains("k does not apply to repo_counts"));
    // A non-numeric k is the tool's refusal, not a UI one.
    let bad = s.get("/search?q=x&k=lots", Some(&c), &[]);
    assert_eq!(bad.status, 400);
    assert!(
        bad.text()
            .contains("error code <code>invalid_argument</code>"),
        "{}",
        bad.text()
    );

    // The arguments the page builds.
    assert_eq!(
        search_args(&params("q=HttpClient")).unwrap(),
        json!({"query": "HttpClient", "syntax": "zoekt", "lines_per_file": 5, "context": 2})
    );
    assert_eq!(
        search_args(&params("q=select:file+x&refs=")).unwrap(),
        json!({"query": "select:file x", "syntax": "zoekt"})
    );
    assert_eq!(
        search_args(&params("q=select:repo+x")).unwrap(),
        json!({"query": "select:repo x", "syntax": "zoekt"})
    );
    assert_eq!(
        search_args(&params("q=x&k=100&lpf=all&refs=refs/**")).unwrap(),
        json!({"query": "x", "syntax": "zoekt", "refs": ["refs/**"], "k": 100, "context": 2})
    );
    // `ctx` is passed as typed in matches mode, and not at all otherwise.
    assert_eq!(
        search_args(&params("q=x&ctx=0")).unwrap()["context"],
        json!(0)
    );
    assert_eq!(
        search_args(&params("q=x&ctx=lots")).unwrap()["context"],
        json!("lots")
    );
    assert!(
        search_args(&params("q=select:file+x&ctx=5"))
            .unwrap()
            .get("context")
            .is_none()
    );
    assert!(
        search_args(&params("q=&k=3")).is_none(),
        "an empty q calls nothing"
    );
}

#[test]
fn status_is_a_function_of_the_error_code() {
    for (code, want) in [
        (ErrorCode::UnknownRepo, 404),
        (ErrorCode::UnknownRef, 404),
        (ErrorCode::UnknownPath, 404),
        (ErrorCode::UnknownCommit, 404),
        (ErrorCode::InvalidQuery, 400),
        (ErrorCode::InvalidRef, 400),
        (ErrorCode::SnapshotExpired, 409),
        (ErrorCode::Internal, 500),
    ] {
        assert_eq!(status_of(code), want, "{code:?}");
    }
    // Hidden and nonexistent refs answer bob alike: same status, same
    // page, in either order.
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(BOB);
    for order in ["", "&order=rank", "&order=canonical"] {
        let hidden = s.get(
            &format!("/search?q=x&refs=refs%2Fheads%2Ffeature-x{order}"),
            Some(&c),
            &[],
        );
        let absent = s.get(
            &format!("/search?q=x&refs=refs%2Fheads%2Ffeature-y{order}"),
            Some(&c),
            &[],
        );
        assert_eq!(hidden.status, absent.status, "{order}");
        assert_eq!(
            mask_csrf(&hidden.text()).replace("feature-x", "feature-?"),
            mask_csrf(&absent.text()).replace("feature-y", "feature-?"),
            "{order}"
        );
    }
}

fn envelope(results: Value) -> Value {
    json!({
        "complete": true, "truncation_reason": null, "exact_topk": true, "order": "canonical",
        "generation": "g", "snapshot": "lfs1.x", "index_lag_s": null,
        "perm_as_of": "2026-01-01T00:00:00Z", "perm_staleness_s": 0, "perm_source": "static",
        "skipped": [], "results": results,
    })
}

fn rendered(q: &str, v: &Value) -> (u16, String) {
    render(
        &params(q),
        Outcome::Ok(v),
        &asset_paths(),
        Some(("u", "c")),
        true,
    )
}

fn row() -> Value {
    json!({"repo": "r/a", "ref": "refs/heads/main", "path": "p.go", "indexed_commit": "c",
           "match_count": 9, "lines": [[1, "x"]], "lines_omitted": 8, "cut_lines": 2})
}

#[test]
fn honesty_fields_are_visible() {
    let (st, t) = rendered("q=x", &envelope(json!([row()])));
    assert_eq!(st, 200);
    for want in [
        "<strong>Complete</strong> · 1 file shown",
        "first k files in canonical order",
        "index lag: unknown",
        "permissions: static, as of 2026-01-01T00:00:00Z (0 s)",
        "+8 more matching lines in this file",
        "href=\"/search?q=x&amp;lpf=all\"",
        "2 lines cut",
        "9 matching lines",
    ] {
        assert!(t.contains(want), "{want}\n{t}");
    }
    assert!(
        !t.contains("lfs1.x") && !t.contains(">g<"),
        "no token, no generation"
    );

    for (kind, hint) in [
        ("k_limit", "raise k"),
        ("budget", "narrow the scope"),
        ("cap", "response size cap: lower k"),
        ("repo_cap", "raise per_repo_limit"),
    ] {
        let mut e = envelope(json!([row()]));
        e["complete"] = json!(false);
        e["exact_topk"] = json!(kind == "k_limit");
        e["truncation_reason"] = json!({"kind": kind, "hint": hint});
        e["index_lag_s"] = json!(12);
        let (_, t) = rendered("q=x&k=7", &e);
        assert!(
            t.contains(&format!("Incomplete: {kind}</strong>")),
            "{kind}"
        );
        assert!(t.contains(hint), "{kind}");
        assert!(t.contains("index lag: 12 s"));
        assert_eq!(
            t.contains("not the exact first k"),
            kind != "k_limit",
            "{kind}"
        );
        // Only k_limit offers more, with k doubled and the first new group.
        assert_eq!(
            t.contains("href=\"/search?q=x&amp;k=14#g7\""),
            kind == "k_limit",
            "{kind}\n{t}"
        );
    }
    // Default k when the URL has none; none past MAX_K.
    let mut e = envelope(json!([]));
    e["complete"] = json!(false);
    e["truncation_reason"] = json!({"kind": "k_limit"});
    let (_, t) = rendered("q=x", &e);
    assert!(t.contains("href=\"/search?q=x&amp;k=100#g50\">More results (k = 100)"));
    let (_, t) = rendered("q=x&k=10000", &e);
    assert!(!t.contains("More results"));

    // Every skipped[] reason, perm_stale, staleness, the hint.
    let reasons = [
        "unknown_ref",
        "budget",
        "repo_cap",
        "no_visible_default",
        "overflow",
        "not_indexed",
        "backend_error",
        "file_too_large",
        "binary",
        "lfs_pointer",
        "symlink",
        "submodule",
        "unsupported_mode",
        "unclassified",
        "ref_not_indexed",
    ];
    let mut e = envelope(json!([]));
    let mut sk: Vec<Value> = reasons
        .iter()
        .enumerate()
        .map(|(i, r)| {
            json!({"reason": r, "scope": {"repo": format!("r/<{i}>"), "ref": "refs/heads/m"},
                   "count": i, "suggested": {"param": "scope", "hint": format!("hint-{r}")}})
        })
        .collect();
    sk.push(json!({"reason": "perm_stale", "count": 1,
                   "suggested": {"param": "scope", "hint": "host h: sync failing"}}));
    e["skipped"] = json!(sk);
    e["complete"] = json!(false);
    e["perm_staleness_s"] = json!(4000);
    e["perm_source"] = json!("synced");
    e["skipped_hint"] = json!("path-only files are not listed");
    let (_, t) = rendered("q=x", &e);
    for r in reasons {
        // D37: a known reason in words, its code beside it.
        let cell = match lanternfish_server::web::view::reason_label(r) {
            Some(l) => format!("<td>{l} ({r})</td>"),
            None => format!("<td>{r}</td>"),
        };
        assert!(t.contains(&cell), "{r}");
        assert!(t.contains(&format!("scope: hint-{r}")), "{r}");
    }
    assert!(t.contains("r/&lt;3&gt;"), "scopes are escaped");
    assert!(t.contains("Incomplete: permissions stale"), "{t}");
    assert!(t.contains("class=\"warn banner\" role=\"alert\">permissions: synced, as of 2026-01-01T00:00:00Z (4000 s) · <strong>stale</strong>"));
    assert!(t.contains("host h: sync failing"));
    assert!(t.contains("path-only files are not listed"));
    assert!(t.contains("Skipped (16)"));

    // Counts rows.
    let (_, t) = rendered(
        "q=select%3Arepo+x",
        &envelope(
            json!([{"repo": "r", "ref": "refs/tags/v1", "indexed_commit": "c",
                         "match_count": 3, "file_count": 2, "exact": false}]),
        ),
    );
    assert!(t.contains("lower bound") && t.contains("1 repo and ref row shown"));
    assert!(t.contains("v1 <span class=\"kind\">tag</span>"));
}

#[test]
fn non_count_queries_refuse_repo_count_rows() {
    let envelope = envelope(
        json!([{"repo": "r", "ref": "refs/heads/m", "indexed_commit": "c",
                                     "match_count": 3, "file_count": 2, "exact": true}]),
    );
    for query in ["q=x", "q=select%3Afile+x"] {
        assert_eq!(rendered(query, &envelope), refused_page(query));
    }
}

#[test]
fn empty_file_and_match_searches_show_the_limits_of_the_requested_mode() {
    let s = serve(core(), tokens(), None, |_| {});
    let cookie = s.sign_in(ALICE);
    for (query, match_lines) in [
        ("r71MissingTerm", true),
        ("select:file r71MissingTerm", false),
    ] {
        let page = s.get(&format!("/search?q={}", enc(query)), Some(&cookie), &[]);
        assert_eq!(page.status, 200);
        let body = page.text();
        assert!(
            body.contains("No results.") && body.contains("0 files shown"),
            "{query}"
        );
        assert_eq!(
            body.contains("matching lines per file"),
            match_lines,
            "{query}"
        );
        assert!(!body.contains("every matching line per file"), "{query}");
    }
}

#[test]
fn file_and_match_queries_refuse_each_others_rows() {
    let file = envelope(
        json!([{"repo": "r", "ref": "refs/heads/m", "indexed_commit": "c",
                                "path": "x.rs", "match_count": 3}]),
    );
    let matches = envelope(json!([row()]));
    for (query, valid, swapped) in [
        ("q=x", &matches, &file),
        ("q=select%3Afile+x", &file, &matches),
    ] {
        assert_eq!(rendered(query, valid).0, 200);
        assert_eq!(rendered(query, swapped), refused_page(query));
    }
}

#[test]
fn repo_count_queries_refuse_match_and_file_rows() {
    let query = "q=select%3Arepo+x";
    let file = json!({"repo": "r", "ref": "refs/heads/m", "indexed_commit": "c",
                      "path": "x.rs", "match_count": 3});
    for item in [row(), file] {
        assert_eq!(
            rendered(query, &envelope(json!([item]))),
            refused_page(query)
        );
    }
}

fn check_repo_count_cap_hint(verify_bytes: u64, kind: &str, hint: &str, frozen_hint: &str) {
    use lanternfish_server::admission::Budgets;
    use lanternfish_server::clock::ManualClock;
    use lanternfish_server::core::{Core, CoreConfig};
    use lanternfish_server::snapshot::StaticSource;
    use lanternfish_server::toolset::{Arm, Toolset};
    use std::sync::Arc;

    for arm in [Arm::Default, Arm::SearchRanked1] {
        let core = Core::with_config(
            Arc::new(StaticSource::new(fixture().snap.clone())),
            visibility(),
            Arc::new(ManualClock::fixed()),
            CoreConfig {
                toolset: Toolset::new(arm, None).unwrap(),
                budgets: Budgets {
                    response_bytes: 1,
                    verify_bytes_interactive: verify_bytes,
                    verify_bytes_batch: verify_bytes,
                    ..Budgets::default()
                }
                .without_wall_time(),
                ..CoreConfig::default()
            },
        );
        let query = "q=select%3Arepo+func";
        let args = search_args(&params(query)).unwrap();
        for ui in [true, false] {
            let answer = tools::call_as(
                &core,
                &Principal::user("alice"),
                "search_code",
                &args,
                CancelToken::new(),
                ui,
            )
            .unwrap()
            .structured;

            assert_eq!(answer["truncation_reason"]["kind"], kind);
            if arm != Arm::Default && !ui {
                assert_eq!(answer["truncation_reason"]["hint"], frozen_hint);
                continue;
            }
            assert_eq!(answer["truncation_reason"]["hint"], hint);
            let (status, page) = rendered(query, &answer);
            assert_eq!(status, 200);
            assert!(page.contains(hint), "{page}");
            assert!(
                !page.contains("lower k") && !page.contains("lines_per_file"),
                "{page}"
            );
        }
    }
}

#[test]
fn repo_counts_cap_hint_offers_a_scope_change() {
    check_repo_count_cap_hint(
        u64::MAX,
        "cap",
        "response size cap: narrow the repository or ref scope",
        "response size cap: lower k or lines_per_file, or use mode=files",
    );
}

#[test]
fn repo_counts_budget_and_cap_hint_reports_both_stops() {
    check_repo_count_cap_hint(
        0,
        "budget",
        "verification budget reached (see skipped[]); response size cap: narrow the repository or ref scope",
        "see skipped[] for what was not verified",
    );
}

#[test]
fn repo_counts_have_no_k_limit_and_distinguish_partial_rows() {
    let query = "q=select%3Arepo+x";
    let row = json!({"repo": "r", "ref": "refs/heads/m", "indexed_commit": "c",
                     "match_count": 3, "file_count": 2, "exact": true});
    for (rows, unit) in [
        (json!([]), "0 repo and ref rows"),
        (json!([row.clone()]), "1 repo and ref row"),
    ] {
        let (status, page) = rendered(query, &envelope(rows));
        assert_eq!(status, 200);
        assert!(
            page.contains(&format!("{unit} shown in canonical order")),
            "{page}"
        );
        assert!(
            !page.contains("first k") && !page.contains("(k ="),
            "{page}"
        );
    }

    // The response cap can omit whole rows while a returned row stays exact.
    let mut other = row.clone();
    other["repo"] = json!("s");
    other["exact"] = json!(false);
    let mut partial = envelope(json!([row, other]));
    partial["complete"] = json!(false);
    partial["exact_topk"] = json!(false);
    partial["truncation_reason"] = json!({"kind": "cap"});
    let (status, page) = rendered(query, &partial);
    assert_eq!(status, 200);
    for want in [
        "Incomplete: cap",
        "2 repo and ref rows shown in canonical order",
        "some rows may be missing",
        "<td>exact</td>",
        "<td>lower bound</td>",
    ] {
        assert!(page.contains(want), "{want}: {page}");
    }
    assert!(
        !page.contains("first k") && !page.contains("(k ="),
        "{page}"
    );
}

/// The repo-counts table shows each row's `indexed_commit` as the browse
/// and file pages do: twelve characters, the whole in the title, escaped
/// in both (rank-ui step 2).
#[test]
fn the_counts_table_shows_the_commit() {
    let count = |c: &str| {
        envelope(
            json!([{"repo": "r", "ref": "refs/heads/m", "indexed_commit": c,
                         "match_count": 3, "file_count": 2, "exact": true}]),
        )
    };
    let full = "0123456789abcdef0123456789abcdef01234567";
    let (st, t) = rendered("q=select%3Arepo+x", &count(full));
    assert_eq!(st, 200);
    assert!(
        t.contains("<div class=\"tscroll\" role=\"region\" aria-label=\"Counts by repository and ref\" tabindex=\"0\"><table class=\"counts\">"),
        "{t}"
    );
    assert!(t.contains("</tbody></table></div>"), "{t}");
    assert!(t.contains("<th scope=\"col\">commit</th>"), "{t}");
    assert!(
        t.contains(&format!(
            "<td><span class=\"commit\" title=\"{full}\">0123456789ab</span></td>"
        )),
        "{t}"
    );
    // A short commit is shown whole.
    let (_, t) = rendered("q=select%3Arepo+x", &count("c"));
    assert!(
        t.contains("<span class=\"commit\" title=\"c\">c</span>"),
        "{t}"
    );
    // Hostile text stays text, in the cell and in the title.
    // Cut at twelve characters, not twelve bytes.
    let (st, t) = rendered("q=select%3Arepo+x", &count("<b>\"x'&<i>éyzz"));
    assert_eq!(st, 200);
    assert!(!t.contains("<b>") && !t.contains("<i>"), "{t}");
    assert!(
        t.contains("title=\"&lt;b&gt;&quot;x&#39;&amp;&lt;i&gt;éyzz\""),
        "{t}"
    );
    assert!(
        t.contains(">&lt;b&gt;&quot;x&#39;&amp;&lt;i&gt;éy</span>"),
        "{t}"
    );
}

#[test]
fn envelope_keys_are_all_known() {
    // An unknown key fails the page closed instead of being dropped.
    let mut e = envelope(json!([]));
    e["new_honesty_field"] = json!(true);
    let (st, t) = rendered("q=x", &e);
    assert_eq!(st, 500);
    assert!(t.contains("The response could not be shown."));
    assert!(!t.contains("Complete"));
    // The keys the server emits, over real calls, are exactly the known set.
    let core = core();
    let mut seen = std::collections::BTreeSet::new();
    for args in [
        json!({"query": "HttpClient", "syntax": "zoekt"}),
        json!({"query": "e", "syntax": "zoekt", "k": 1}),
        json!({"query": "select:repo e", "syntax": "zoekt", "refs": ["refs/**"]}),
        json!({"query": "select:file e", "syntax": "zoekt", "refs": ["refs/heads/nope"]}),
        json!({"query": "e", "syntax": "zoekt", "refs": ["refs/**"], "lines_per_file": 1}),
    ] {
        let o = tools::call(
            &core,
            &Principal::user("alice"),
            "search_code",
            &args,
            CancelToken::new(),
        )
        .unwrap();
        for k in o.structured.as_object().unwrap().keys() {
            assert!(
                ENVELOPE_KEYS.contains(&k.as_str()),
                "unknown envelope key {k}"
            );
            seen.insert(k.clone());
        }
        let query = lanternfish_server::web::url::encode_component(args["query"].as_str().unwrap());
        let (st, _) = rendered(&format!("q={query}"), &o.structured);
        assert_eq!(st, 200, "{args}");
    }
    for k in ENVELOPE_KEYS {
        // `before` is on a page reached with a cursor only;
        // `budget_profile` under a non-default profile only (D81); `rank`
        // on a ranked answer only (`ranked_answers_render`).
        assert!(
            seen.contains(k)
                || k == "skipped_hint"
                || k == "query_note"
                || k == "before"
                || k == "budget_profile"
                || k == "rank"
                // History answers only (S3; `/search` refuses them).
                || k == "history"
                || k == "meta",
            "{k} never seen"
        );
    }
}

/// R10: a ranked answer (`rank` in the envelope, `category` on each row of
/// the default arm) is a page, not "could not be shown"; any other unknown
/// key still fails the page closed.
#[test]
fn ranked_answers_render() {
    let core = core();
    for args in [
        json!({"query": "HttpClient", "syntax": "zoekt", "order": "rank"}),
        json!({"query": "select:file e", "syntax": "zoekt", "refs": ["refs/**"], "order": "rank"}),
    ] {
        let o = tools::call(
            &core,
            &Principal::user("alice"),
            "search_code",
            &args,
            CancelToken::new(),
        )
        .unwrap();
        let v = &o.structured;
        assert_eq!(v["order"], "rank", "{args}");
        assert!(v["rank"]["profile"].is_string(), "{args}: {v}");
        let rows = v["results"].as_array().unwrap();
        assert!(!rows.is_empty(), "{args}");
        assert!(rows.iter().all(|r| r["category"].is_string()), "{args}");
        for k in v.as_object().unwrap().keys() {
            assert!(
                ENVELOPE_KEYS.contains(&k.as_str()),
                "unknown envelope key {k}"
            );
        }
        let q = lanternfish_server::web::url::encode_component(args["query"].as_str().unwrap());
        let query = format!("q={q}");
        let (st, t) = rendered(&query, v);
        assert_eq!(st, 200, "{args}\n{t}");
        assert!(!t.contains("The response could not be shown."), "{args}");

        // Unknown keys inside `rank` or on a ranked row still fail closed.
        let mut bad = v.clone();
        bad["rank"]["new_rank_field"] = json!(1);
        assert_eq!(rendered(&query, &bad).0, 500, "{args}");
        let mut bad = v.clone();
        bad["results"][0]["score"] = json!(0.5);
        assert_eq!(rendered(&query, &bad).0, 500, "{args}");
        // So do a profile or a category the server does not have.
        let mut bad = v.clone();
        bad["rank"]["profile"] = json!("x");
        assert_eq!(rendered(&query, &bad).0, 500, "{args}");
        let mut bad = v.clone();
        bad["results"][0]["category"] = json!("anything");
        assert_eq!(rendered(&query, &bad).0, 500, "{args}");

        // The panel names the profile (ranking design §8.5); the order
        // link offers canonical order; no score.
        let profile = v["rank"]["profile"].as_str().unwrap();
        let version = v["rank"]["version"].as_str().unwrap();
        assert!(
            t.contains(&format!(
                "best k files, ranked ({profile}, weights {version})"
            )),
            "{t}"
        );
        assert!(t.contains(&format!("Order: <a href=\"/search?{query}&amp;order=canonical\">canonical</a> · <strong aria-current=\"true\">ranked</strong>")), "{t}");
        assert!(!t.contains("score"), "{t}");
        assert!(!t.contains("first k files in"), "{t}");
    }

    // Not the exact best k: said, with the stop and the tool's hint.
    let mut e = envelope(json!([row()]));
    e["order"] = json!("rank");
    e["rank"] = json!({"profile": "strict", "version": "r2"});
    e["complete"] = json!(false);
    e["exact_topk"] = json!(false);
    e["truncation_reason"] = json!({"kind": "budget", "hint": "narrow the scope"});
    let (st, t) = rendered("q=x&k=7", &e);
    assert_eq!(st, 200, "{t}");
    for want in [
        "Incomplete: budget</strong>",
        "narrow the scope",
        "not the exact best k, ranked (strict, weights r2): a larger k can change these",
    ] {
        assert!(t.contains(want), "{want}\n{t}");
    }
    assert!(!t.contains("best k files, ranked"), "{t}");

    // A canonical answer offers the ranked order, k kept.
    let (_, t) = rendered("q=x&k=7", &envelope(json!([row()])));
    assert!(t.contains("Order: <strong aria-current=\"true\">canonical</strong> · <a href=\"/search?q=x&amp;k=7&amp;order=rank\">ranked</a>"), "{t}");
    // Where ranking is off, no order link.
    let (_, t) = render(
        &params("q=x"),
        Outcome::Ok(&envelope(json!([row()]))),
        &asset_paths(),
        Some(("u", "c")),
        false,
    );
    assert!(!t.contains("Order:"), "{t}");
}

/// R107 (review L3): a match in a file at a non-UTF-8 path shows on the
/// page as an incomplete answer with the reason in words.
#[test]
fn a_non_utf8_path_match_is_named_on_the_page() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let t = s
        .get("/search?q=NON_UTF8_PATH_MARKER", Some(&c), &[])
        .text();
    assert!(!t.contains("<strong>Complete</strong>"), "{t}");
    assert!(t.contains("non_utf8_path"), "{t}");
    assert!(
        t.contains("<strong>Incomplete: files at paths that are not valid UTF-8</strong>"),
        "{t}"
    );
}

/// A ranked page shows exactly the rows the canonical page shows (ranking
/// design §6: order only, never membership), for a person with hidden
/// refs and one without, and the query help page names the order.
#[test]
fn ranked_pages_show_the_canonical_rows() {
    let s = serve(core(), tokens(), None, |_| {});
    for who in [ALICE, BOB] {
        let c = s.sign_in(who);
        // `profile = "auto"` resolves per person (D53): alice sees every
        // ref (open), bob has refs hidden from him (strict).
        let profile = if who == ALICE { "open" } else { "strict" };
        for q in [
            "/search?q=HttpClient&k=10000&refs=refs%2F**",
            // Rescoped (R107): edge's file at a non-UTF-8 path matches `e`.
            "/search?q=select%3Afile+e+-repo%3A%5Efixtures%2Fedge%24&k=10000&refs=refs%2F**",
            "/search?q=func&k=10000",
            "/search?q=e+-repo%3A%5Efixtures%2Fedge%24&k=10000&refs=refs%2F**",
        ] {
            let canon = s.get(q, Some(&c), &[]).text();
            let ranked = s.get(&format!("{q}&order=rank"), Some(&c), &[]).text();
            assert!(canon.contains("<strong>Complete</strong>"), "{q}: {canon}");
            assert!(
                ranked.contains("<strong>Complete</strong>"),
                "{q}: {ranked}"
            );
            assert!(
                ranked.contains(&format!("ranked ({profile}, weights ")),
                "{who} {q}: {ranked}"
            );
            let key = |t: &str| {
                let mut g: Vec<String> = page_groups(t).iter().map(|g| format!("{g:?}")).collect();
                g.sort();
                g
            };
            assert_eq!(key(&canon), key(&ranked), "{who} {q}");
        }
        // explain_query adds `rank` under ranked order: a page, not a 500.
        let r = s.get("/explain?q=func&order=rank", Some(&c), &[]);
        assert_eq!(r.status, 200, "{}", r.text());
        let t = r.text();
        assert!(!t.contains("could not be shown"), "{t}");
        assert!(
            t.contains(&format!(
                "<dt>Order</dt><dd>ranked ({profile} profile, weights "
            )),
            "{who}: {t}"
        );
        let t = s.get("/explain?q=func", Some(&c), &[]).text();
        assert!(t.contains("<dt>Order</dt><dd>canonical</dd>"), "{t}");
    }
}

/// `view::CategoryV` is `rank::Category`: the two matches below are
/// exhaustive, so either list gaining or losing a value fails to compile;
/// and each value reads back as itself from the server's wire name.
#[test]
fn the_category_mirror_is_the_server_list() {
    use lanternfish_server::rank::Category as C;
    use lanternfish_server::web::view::CategoryV as V;
    fn to_v(c: C) -> V {
        match c {
            C::Vendored => V::Vendored,
            C::Generated => V::Generated,
            C::Test => V::Test,
            C::Docs => V::Docs,
            C::Source => V::Source,
        }
    }
    fn to_c(v: V) -> C {
        match v {
            V::Vendored => C::Vendored,
            V::Generated => C::Generated,
            V::Test => C::Test,
            V::Docs => C::Docs,
            V::Source => C::Source,
        }
    }
    for c in [C::Vendored, C::Generated, C::Test, C::Docs, C::Source] {
        let got: V = serde_json::from_value(json!(c.as_str())).unwrap();
        assert_eq!(got, to_v(c), "{c:?}");
        assert_eq!(to_c(got), c);
    }
}

/// B7 (D83): under `[serve.rank] default_order = "rank"` the page
/// sends no `order`, so every answer it gets is ranked (`rank` in the
/// envelope, `category` on each row). Every such page is a page, not
/// "could not be shown": matches, files, and a next page.
#[test]
fn default_rank_order_pages_render() {
    // The UI's own call, as the page makes it, is really ranked.
    let core = ranked_core();
    for q in [
        "q=HttpClient&refs=refs%2F**",
        "q=select%3Afile+e&refs=refs%2F**",
    ] {
        let args = search_args(&params(q)).unwrap();
        assert!(args.get("order").is_none(), "{args}");
        let v = tools::call_as(
            &core,
            &Principal::user("alice"),
            "search_code",
            &args,
            CancelToken::new(),
            true,
        )
        .unwrap()
        .structured;
        assert_eq!(v["order"], "rank", "{q}: {v}");
        assert!(v["rank"]["profile"].is_string(), "{q}: {v}");
        let rows = v["results"].as_array().unwrap();
        assert!(!rows.is_empty(), "{q}");
        assert!(rows.iter().all(|r| r["category"].is_string()), "{q}: {v}");
    }
    let s = serve(ranked_core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let mut followed = 0;
    for u in [
        "/search?q=HttpClient&refs=refs%2F**",
        "/search?q=select%3Afile+e&refs=refs%2F**",
        "/search?q=func&k=1",
    ] {
        let r = s.get(u, Some(&c), &[]);
        let t = r.text();
        assert_eq!(r.status, 200, "{u}\n{t}");
        assert!(!t.contains("The response could not be shown."), "{u}");
        // No `order` in the URL, a ranked answer: the page says ranked, in
        // the panel and in the order link, and never canonical.
        assert!(t.contains(", ranked ("), "{u}: {t}");
        assert!(
            t.contains("<strong aria-current=\"true\">ranked</strong>"),
            "{u}: {t}"
        );
        assert!(
            !t.contains("<strong aria-current=\"true\">canonical</strong>"),
            "{u}: {t}"
        );
        assert!(!t.contains("first k files in"), "{u}: {t}");
        assert!(!page_groups(&t).is_empty(), "{u}");
        // A next page of a ranked answer (`before` and the cursor) too.
        if let Some(next) = next_link(&t) {
            let r = s.get(&next, Some(&c), &[]);
            let t = r.text();
            assert_eq!(r.status, 200, "{next}\n{t}");
            assert!(!t.contains("The response could not be shown."), "{next}");
            assert!(t.contains(", ranked ("), "{next}: {t}");
            assert!(
                t.contains("<strong aria-current=\"true\">ranked</strong>"),
                "{next}: {t}"
            );
            followed += 1;
        }
    }
    assert!(followed > 0, "no ranked next page was reached");
}

/// On `search_ranked1` the UI's searches are ranked too, and the rows
/// carry no `category` (a frozen arm's rows never gain a key): the page
/// renders.
#[test]
fn ranked1_arm_pages_render() {
    let core = ranked1_core();
    for q in [
        "q=HttpClient&refs=refs%2F**",
        "q=select%3Afile+e&refs=refs%2F**",
    ] {
        let args = search_args(&params(q)).unwrap();
        let v = tools::call_as(
            &core,
            &Principal::user("alice"),
            "search_code",
            &args,
            CancelToken::new(),
            true,
        )
        .unwrap()
        .structured;
        assert_eq!(v["order"], "rank", "{q}: {v}");
        assert!(v["rank"]["profile"].is_string(), "{q}: {v}");
        let rows = v["results"].as_array().unwrap();
        assert!(!rows.is_empty(), "{q}");
        assert!(rows.iter().all(|r| r.get("category").is_none()), "{q}: {v}");
    }
    let s = serve(ranked1_core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    for u in [
        "/search?q=HttpClient&refs=refs%2F**",
        "/search?q=select%3Afile+e&refs=refs%2F**",
        "/explain?q=HttpClient",
    ] {
        let r = s.get(u, Some(&c), &[]);
        let t = r.text();
        assert_eq!(r.status, 200, "{u}\n{t}");
        assert!(!t.contains("Internal error"), "{u}: {t}");
    }
}

/// A ranked answer around `results`, as `rendered` takes it.
fn ranked(results: Value, profile: &str) -> Value {
    let mut e = envelope(results);
    e["order"] = json!("rank");
    e["rank"] = json!({"profile": profile, "version": "r2"});
    e
}

/// The page a `search_code` answer the reader refuses gets, for `q`: an
/// unknown key in the envelope.
fn refused_page(q: &str) -> (u16, String) {
    let mut e = ranked(json!([row()]), "strict");
    e["new_envelope_field"] = json!(1);
    rendered(q, &e)
}

/// Item 4 of rank-ui step 2, one direction: `rank` without `order:
/// "rank"` is a server bug, refused with exactly the page an unreadable
/// answer gets (it names no field, value or count).
#[test]
fn rank_without_order_rank_is_refused() {
    for q in ["q=x", "q=x&order=rank", "q=x&order=canonical"] {
        let mut e = ranked(json!([row()]), "strict");
        e["order"] = json!("canonical");
        let (st, t) = rendered(q, &e);
        assert_eq!(st, 500, "{q}\n{t}");
        assert_eq!((st, t), refused_page(q), "{q}");
    }
    // `rank: null` is no rank: a canonical answer, shown.
    let mut e = envelope(json!([row()]));
    e["rank"] = Value::Null;
    assert_eq!(rendered("q=x", &e).0, 200);
}

/// The other direction: `order: "rank"` without `rank`.
#[test]
fn order_rank_without_rank_is_refused() {
    for q in ["q=x", "q=x&order=rank", "q=x&order=canonical"] {
        for rank in [None, Some(Value::Null)] {
            let mut e = envelope(json!([row()]));
            e["order"] = json!("rank");
            if let Some(r) = &rank {
                e["rank"] = r.clone();
            }
            let (st, t) = rendered(q, &e);
            assert_eq!(st, 500, "{q} {rank:?}\n{t}");
            assert_eq!((st, t), refused_page(q), "{q} {rank:?}");
        }
    }
}

/// Items 1 and 2: the order link marks the ANSWER's order, whatever the
/// URL says or leaves out, under a canonical and a ranked default; the
/// other choice keeps `k` and drops the cursor; the panel agrees with the
/// link.
#[test]
fn the_order_link_marks_the_answers_order() {
    for (default, core) in [("canonical", core()), ("rank", ranked_core())] {
        let s = serve(core, tokens(), None, |_| {});
        let c = s.sign_in(ALICE);
        for asked in [None, Some("canonical"), Some("rank")] {
            let u = match asked {
                Some(o) => format!("/search?q=HttpClient&k=7&order={o}"),
                None => "/search?q=HttpClient&k=7".to_string(),
            };
            let r = s.get(&u, Some(&c), &[]);
            let t = r.text();
            assert_eq!(r.status, 200, "{u}\n{t}");
            let now = asked.unwrap_or(default);
            let (label, other, other_label) = match now {
                "rank" => ("ranked", "canonical", "canonical"),
                _ => ("canonical", "rank", "ranked"),
            };
            assert!(
                t.contains(&format!("<strong aria-current=\"true\">{label}</strong>")),
                "{u}: {t}"
            );
            // One mark in the order line ("Context lines" has its own).
            let a = t.find("<p class=\"ctxchoice\">Order:").unwrap();
            let line = &t[a..a + t[a..].find("</p>").unwrap()];
            assert_eq!(line.matches("aria-current=\"true\"").count(), 1, "{line}");
            assert!(
                t.contains(&format!(
                    "<a href=\"/search?q=HttpClient&amp;k=7&amp;order={other}\">{other_label}</a>"
                )),
                "{u}: {t}"
            );
            // The panel says the same order as the link.
            assert_eq!(t.contains(", ranked ("), now == "rank", "{u}: {t}");
            assert_eq!(
                t.contains("canonical order"),
                now == "canonical",
                "{u}: {t}"
            );
        }
    }
    // From a later page: the switch is the first page of the other order.
    let (st, t) = rendered(
        "q=x&k=7&order=rank&cursor=lfc1.AAAAAAAAAAAAAAAAAAAAAA",
        &ranked(json!([row()]), "strict"),
    );
    assert_eq!(st, 200, "{t}");
    assert!(
        t.contains("Order: <a href=\"/search?q=x&amp;k=7&amp;order=canonical\">canonical</a> · <strong aria-current=\"true\">ranked</strong>"),
        "{t}"
    );
}

/// Item 1: the header's search box carries no `order` (a new query starts
/// in the server's default order), on a ranked page and an explicit one.
#[test]
fn the_header_box_carries_no_order() {
    for q in ["q=x", "q=x&order=rank", "q=x&order=canonical"] {
        let (_, t) = rendered(q, &ranked(json!([row()]), "strict"));
        let a = t.find("<form class=\"qform\"").unwrap();
        let form = &t[a..a + t[a..].find("</form>").unwrap()];
        assert!(!form.contains("order"), "{q}: {form}");
    }
}

/// Item 3: the panel names the answer's profile, exact or not; no score;
/// the row's category is not on the page.
#[test]
fn the_panel_names_the_profile() {
    for profile in ["strict", "open"] {
        let mut r = row();
        r["category"] = json!("vendored");
        let (st, t) = rendered("q=x", &ranked(json!([r.clone()]), profile));
        assert_eq!(st, 200, "{t}");
        assert!(
            t.contains(&format!(
                "best k files, ranked ({profile}, weights r2) · index lag"
            )),
            "{t}"
        );
        assert!(!t.contains("score") && !t.contains("vendored"), "{t}");
        // No budget line under the default budgets.
        assert!(!t.contains(">budget: "), "{t}");
        let mut e = ranked(json!([r]), profile);
        e["complete"] = json!(false);
        e["exact_topk"] = json!(false);
        e["truncation_reason"] = json!({"kind": "budget", "hint": "h"});
        let (_, t) = rendered("q=x", &e);
        assert!(
            t.contains(&format!(
                "not the exact best k, ranked ({profile}, weights r2): a larger k can change these"
            )),
            "{t}"
        );
    }
    // A non-default budget profile is a panel line (D81), canonical or
    // ranked.
    for (budget, e) in [
        ("eval", envelope(json!([row()]))),
        ("parity", ranked(json!([row()]), "strict")),
    ] {
        let mut e = e;
        e["budget_profile"] = json!(budget);
        let (st, t) = rendered("q=x", &e);
        assert_eq!(st, 200, "{t}");
        assert!(
            t.contains(&format!("<p class=\"meta\">budget: {budget}</p>")),
            "{t}"
        );
    }
    // A name the server does not have fails closed.
    let mut e = envelope(json!([row()]));
    e["budget_profile"] = json!("default");
    assert_eq!(rendered("q=x", &e).0, 500);
}

/// `rank.eval` is served to agents only: one reaching the page is the
/// generic refusal, byte for byte (rank-ui design).
#[test]
fn rank_eval_is_refused() {
    for eval in [
        json!({"profile": "strict"}),
        json!({"weights": "r1"}),
        json!({}),
    ] {
        let mut e = ranked(json!([row()]), "strict");
        e["rank"]["eval"] = eval.clone();
        let (st, t) = rendered("q=x", &e);
        assert_eq!(st, 500, "{eval}\n{t}");
        assert_eq!((st, t), refused_page("q=x"), "{eval}");
    }
}

/// `view::BudgetProfileV` is the server's non-default
/// `admission::BudgetProfile` list, both ways: each match below is
/// exhaustive, so a profile added on either side fails to compile; each
/// reads back from its wire name.
#[test]
fn the_budget_profile_mirror_is_the_server_list() {
    use lanternfish_server::admission::BudgetProfile as P;
    use lanternfish_server::web::view::BudgetProfileV as V;
    fn to_v(p: P) -> Option<V> {
        match p {
            P::Default => None,
            P::Parity => Some(V::Parity),
            P::Eval => Some(V::Eval),
        }
    }
    fn to_p(v: V) -> P {
        match v {
            V::Parity => P::Parity,
            V::Eval => P::Eval,
        }
    }
    for p in [P::Default, P::Parity, P::Eval] {
        let got: Result<V, _> = serde_json::from_value(json!(p.as_str()));
        assert_eq!(got.ok(), to_v(p), "{p:?}");
        if let Some(v) = to_v(p) {
            assert_eq!(v.as_str(), p.as_str());
            assert_eq!(to_p(v).as_str(), p.as_str());
        }
    }
}

/// The list of fields read and not shown is exactly the rank-ui
/// design's: a new entry cannot arrive without changing this test.
#[test]
fn the_not_shown_list_is_pinned() {
    use lanternfish_server::web::view::NOT_SHOWN;
    let got: Vec<(&str, &str)> = NOT_SHOWN.iter().map(|(p, f, _)| (*p, *f)).collect();
    assert_eq!(
        got,
        [
            ("/search", "results[].category"),
            ("/search", "generation"),
            ("/search", "snapshot"),
            ("/explain", "generation"),
            ("/explain", "snapshot"),
            ("/explain", "order"),
            ("/explain", "exact_topk"),
            ("/history", "generation"),
            ("/history", "snapshot"),
            ("/history", "exact_topk"),
            ("/blame", "generation"),
            ("/blame", "snapshot"),
            ("/blame", "exact_topk"),
            ("/search type:commit", "generation"),
            ("/search type:commit", "snapshot"),
            ("/commits", "generation"),
            ("/commits", "snapshot"),
            ("/commits", "results.commits[].parents[]"),
            ("/commits", "results.commits[].committer.name"),
            ("/commits", "results.commits[].committer.email"),
            ("/commits", "results.commits[].committer.tz"),
            ("/commit", "generation"),
            ("/commit", "snapshot"),
            ("/compare", "generation"),
            ("/compare", "snapshot"),
            ("/compare", "exact_topk"),
            ("/compare", "results.base.ref"),
            ("/compare", "results.head.ref"),
            ("/compare", "results.changes[].kind"),
            ("/compare", "results.changes[].old_mode"),
            ("/compare", "results.changes[].new_mode"),
            ("/compare", "results.changes[].old_blob"),
            ("/compare", "results.changes[].new_blob"),
            ("/compare path", "generation"),
            ("/compare path", "snapshot"),
            ("/compare path", "exact_topk"),
            ("/compare path", "results.base.ref"),
            ("/compare path", "results.head.ref"),
        ]
    );
    for (p, f, why) in NOT_SHOWN {
        assert!(why.len() > 20, "{p} {f}: a reason");
    }
}

/// The fields a page does not read at all and refuses (rank-ui
/// review): pinned like `NOT_SHOWN`, and no field is on both lists.
#[test]
fn the_refused_list_is_pinned() {
    use lanternfish_server::web::view::{NOT_SHOWN, REFUSED};
    let got: Vec<(&str, &str)> = REFUSED.iter().map(|(p, f, _)| (*p, *f)).collect();
    assert_eq!(
        got,
        [
            ("/search", "results[].score"),
            ("/search", "history"),
            ("/search", "meta"),
            ("/search", "skipped[].walked_until"),
            ("/search type:commit", "rank"),
            ("/explain", "rank"),
            ("/explain", "before"),
            ("/explain", "cursor"),
            ("/explain", "history"),
            ("/explain", "meta"),
            ("/explain", "skipped[].walked_until"),
            ("/history", "rank"),
            ("/history", "before"),
            ("/history", "cursor"),
            ("/blame", "rank"),
            ("/blame", "before"),
            ("/blame", "cursor"),
            ("/commits", "rank"),
            ("/commits", "before"),
            ("/commits", "cursor"),
            ("/commit", "rank"),
            ("/commit", "before"),
            ("/commit", "cursor"),
            ("/commit", "history"),
            ("/commit", "meta"),
            ("/commit", "skipped[].walked_until"),
            ("/compare", "rank"),
            ("/compare", "before"),
            ("/compare", "cursor"),
            ("/compare", "history"),
            ("/compare", "meta"),
            ("/compare", "skipped[].walked_until"),
            ("/compare path", "rank"),
            ("/compare path", "before"),
            ("/compare path", "cursor"),
            ("/compare path", "history"),
            ("/compare path", "meta"),
            ("/compare path", "skipped[].walked_until"),
        ]
    );
    for (p, f, why) in REFUSED {
        assert!(why.starts_with("not read: "), "{p} {f}: a reason");
        assert!(
            !NOT_SHOWN.iter().any(|(q, g, _)| q == p && g == f),
            "{p} {f}: on both lists"
        );
    }
}

/// Every `REFUSED` field of `/search`, added to an answer the page shows,
/// makes it the unreadable-answer page, byte for byte.
#[test]
fn every_refused_field_fails_the_page_closed() {
    use lanternfish_server::web::view::REFUSED;
    let unreadable = refused_page("q=x");
    let mut n = 0;
    for (_, f, _) in REFUSED.iter().filter(|(p, _, _)| *p == "/search") {
        let mut e = ranked(json!([row()]), "strict");
        // A skip to carry `walked_until`.
        e["skipped"] = json!([{"reason": "budget", "scope": {"repo": "r/a"},
            "suggested": {"param": "k", "hint": "h"}}]);
        assert_eq!(rendered("q=x", &e).0, 200);
        // Each a value the reader accepts, so the refusal is the page's.
        let v = match *f {
            "history" => json!([{"repo": "r/a", "commits_walked": 1, "commits_in_scope": 2}]),
            "meta" => json!({"merges": "no diff"}),
            _ => json!(1),
        };
        match f.split_once("[].") {
            Some((list, key)) => e[list][0][key] = v,
            None => e[*f] = v,
        }
        assert_eq!(rendered("q=x", &e), unreadable, "{f}");
        n += 1;
    }
    assert_eq!(n, 4);
}

/// An envelope `order` other than the three the server writes
/// (`canonical`, `rank`, the nav tools' `nav_role`) fails the page closed
/// (rank-ui review L3); a search answer's own two are `canonical`
/// and `rank`, so `/search` refuses `nav_role` as well.
#[test]
fn an_unknown_order_is_refused() {
    let unreadable = refused_page("q=x");
    for o in [
        json!("bogus"),
        json!("Rank"),
        // The nav tools' order: an answer of search rows never has it.
        json!("nav_role"),
        // The history tools' order: the search page takes history modes
        // in S5 (design history §10), not before.
        json!("history"),
        json!(""),
        json!(null),
        json!(1),
    ] {
        let mut e = envelope(json!([row()]));
        e["order"] = o.clone();
        assert_eq!(rendered("q=x", &e), unreadable, "{o}");
    }
    // The two a search answer has are pages.
    assert_eq!(rendered("q=x", &envelope(json!([row()]))).0, 200);
    assert_eq!(rendered("q=x", &ranked(json!([row()]), "strict")).0, 200);
}

/// `view::OrderV` is the server's `rank::Order`, both ways, plus the nav
/// tools' `nav_role`: each match below is exhaustive, so a variant added
/// on either side fails to compile; each reads back from the server's own
/// wire name. That `nav_role` is what the nav tools write is pinned by the
/// `/symbol` pages in `web_nav.rs`, which read real nav answers.
#[test]
fn the_order_mirror_is_the_server_list() {
    use lanternfish_server::rank::Order as O;
    use lanternfish_server::web::view::OrderV as V;
    fn to_v(o: O) -> V {
        match o {
            O::Canonical => V::Canonical,
            O::Rank => V::Rank,
        }
    }
    fn to_o(v: V) -> Option<O> {
        match v {
            V::Canonical => Some(O::Canonical),
            V::Rank => Some(O::Rank),
            V::NavRole | V::History => None,
        }
    }
    for o in [O::Canonical, O::Rank] {
        let wire = serde_json::to_value(o).unwrap();
        let v: V = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(v, to_v(o), "{wire}");
        assert_eq!(to_o(v), Some(o));
        assert_eq!(json!(v.as_str()), wire);
    }
    let v: V = serde_json::from_value(json!("nav_role")).unwrap();
    assert_eq!((v, v.as_str(), to_o(v)), (V::NavRole, "nav_role", None));
    let v: V = serde_json::from_value(json!("history")).unwrap();
    assert_eq!((v, v.as_str(), to_o(v)), (V::History, "history", None));
}

/// `rank` on a repo-counts answer is refused with the unreadable-answer
/// page (rank-ui review L5): `search_code` never ranks repo counts,
/// so the panel would claim a ranking that never happened.
#[test]
fn rank_on_repo_counts_is_refused() {
    let counts = json!([{"repo": "r", "ref": "refs/heads/m", "indexed_commit": "c",
                         "match_count": 3, "file_count": 2, "exact": true}]);
    let query = "q=select%3Arepo+x";
    assert_eq!(rendered(query, &envelope(counts.clone())).0, 200);
    for p in ["strict", "open"] {
        assert_eq!(
            rendered(query, &ranked(counts.clone(), p)),
            refused_page(query),
            "{p}"
        );
    }
    // With no rows to distinguish the mode, the request still identifies
    // counts and the same refusal applies.
    assert_eq!(
        rendered(query, &ranked(json!([]), "strict")),
        refused_page(query)
    );
    // The server agrees: with no `order` it answers repo counts canonical,
    // without `rank`, on a ranked-default core too; an explicit `order` on
    // repo counts is the tool's refusal.
    for c in [core(), web::ranked_core()] {
        let call = |a: &Value| {
            tools::call_as(
                &c,
                &Principal::user("alice"),
                "search_code",
                a,
                CancelToken::new(),
                true,
            )
        };
        let o = call(&json!({"query": "select:repo e", "syntax": "zoekt"}))
            .unwrap()
            .structured;
        assert_eq!(o["order"], "canonical", "{o}");
        assert!(o.get("rank").is_none(), "{o}");
        assert!(!o["results"].as_array().unwrap().is_empty(), "{o}");
        for order in ["rank", "canonical"] {
            let e = call(&json!({"query": "select:repo e", "syntax": "zoekt", "order": order}))
                .unwrap_err();
            assert_eq!(e.code, ErrorCode::InvalidQuery, "{order}");
        }
    }
}

/// An `order` in a repo-counts page's URL is kept there and not sent to
/// the tool, which refuses any `order` on repo counts (a design decision, like
/// `ctx`): the page is the counts table (200), its panel names the
/// answer's own order (canonical), and it has no Order link pair. The
/// same server's matches page has the pair, so the absence is the mode's.
#[test]
fn an_order_on_repo_counts_is_kept_in_the_url_and_not_sent() {
    for (default, core) in [("canonical", core()), ("rank", ranked_core())] {
        let s = serve(core, tokens(), None, |_| {});
        let c = s.sign_in(ALICE);
        let m = s
            .get("/search?q=HttpClient&order=rank", Some(&c), &[])
            .text();
        assert!(
            m.contains("<p class=\"ctxchoice\">Order:"),
            "{default}: {m}"
        );
        for o in ["rank", "canonical"] {
            let u = format!("/search?q=select%3Arepo+e&order={o}");
            let r = s.get(&u, Some(&c), &[]);
            let t = r.text();
            assert_eq!(r.status, 200, "{default} {u}\n{t}");
            assert!(t.contains("<table class=\"counts\""), "{default} {u}: {t}");
            assert!(t.contains("canonical order"), "{default} {u}: {t}");
            assert!(!t.contains("ranked ("), "{default} {u}: {t}");
            assert!(!t.contains("Order:"), "{default} {u}: {t}");
            assert!(!t.contains("aria-current=\"true\">"), "{default} {u}: {t}");
        }
    }
    // The request drops it; another mode keeps it.
    for q in [
        "q=select%3Arepo+e&order=rank",
        "q=select%3Arepo+e&order=canonical",
    ] {
        assert!(
            search_args(&params(q)).unwrap().get("order").is_none(),
            "{q}"
        );
    }
    assert_eq!(
        search_args(&params("q=e&order=rank")).unwrap()["order"],
        "rank"
    );
}

/// Item 5: every field `/search` reads is on the page, except those
/// `view::NOT_SHOWN` lists with a reason (and those are not). A matches,
/// a files and a repo-counts answer, each with every key the reader knows,
/// at every level (a real ranked answer's keys are checked to be in it).
/// "On the page" is the page's bytes: a field that reaches only a link or
/// an attribute (the `cursor` in the Next link, a match row's
/// `indexed_commit` in its pinned links) counts as shown.
#[test]
fn every_read_field_is_shown_or_listed() {
    let full = json!({
        "complete": false,
        "truncation_reason": {"kind": "k_limit", "hint": "hintA"},
        "exact_topk": true,
        "order": "rank",
        "rank": {"profile": "strict", "version": "verA"},
        "budget_profile": "eval",
        "generation": "genA",
        "snapshot": "snapA",
        "index_lag_s": 101,
        "perm_as_of": "asofA",
        "perm_staleness_s": 102,
        "perm_source": "srcA",
        "skipped": [{"reason": "reasonA", "scope": {"repo": "srepoA", "ref": "srefA"},
                     "count": 103, "suggested": {"param": "paramA", "hint": "shintA"}}],
        "skipped_hint": "noteA",
        "query_note": "noteQ",
        "before": 104,
        "cursor": "curA",
        "results": [{"repo": "repoA", "ref": "refs/heads/refA", "path": "dirA/pathA",
                     "indexed_commit": "commitA", "match_count": 105,
                     "lines": [[106, "lineA"]], "lines_omitted": 107, "cut_lines": 108,
                     "context": [[109, "ctxA"]], "context_cut_lines": 110,
                     "context_cut": "response_size", "category": "source",
                     "text_lossy": true}],
    });
    let keys: std::collections::BTreeSet<&str> = full
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    // Every envelope key but those the page refuses (`view::REFUSED`).
    let want: std::collections::BTreeSet<&str> = ENVELOPE_KEYS
        .into_iter()
        .filter(|k| {
            !lanternfish_server::web::view::REFUSED
                .iter()
                .any(|(p, f, _)| *p == "/search" && f == k)
        })
        .collect();
    assert_eq!(keys, want, "the answer holds every envelope key");
    // Every key a real ranked row has is in the answer's rows.
    let row_keys: std::collections::BTreeSet<String> = full["results"][0]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    for args in [
        json!({"query": "HttpClient", "syntax": "zoekt", "order": "rank", "context": 2}),
        json!({"query": "select:file e", "syntax": "zoekt", "refs": ["refs/**"], "order": "rank"}),
    ] {
        let o = tools::call_as(
            &core(),
            &Principal::user("alice"),
            "search_code",
            &args,
            CancelToken::new(),
            true,
        )
        .unwrap();
        for r in o.structured["results"].as_array().unwrap() {
            for k in r.as_object().unwrap().keys() {
                assert!(row_keys.contains(k), "{k} of a real row is not checked");
            }
        }
        // And every key at every level: the envelope's objects
        // (`truncation_reason`, `skipped[].suggested`, `rank`) included.
        assert!(o.structured["rank"].is_object(), "{}", o.structured);
        keys_within(&o.structured, &full, "");
    }
    let order_canonical = |v: &mut Value| {
        v["order"] = json!("canonical");
        v.as_object_mut().unwrap().remove("rank");
    };
    let budget_parity = |v: &mut Value| v["budget_profile"] = json!("parity");
    let profile_open = |v: &mut Value| v["rank"]["profile"] = json!("open");
    let category_test = |v: &mut Value| v["results"][0]["category"] = json!("test");
    let cut_deadline = |v: &mut Value| v["results"][0]["context_cut"] = json!("deadline");
    // Closed values and tied fields get a change the reader accepts. The
    // files answer takes the first four, the counts answer the first one.
    let changes: [Change<'_>; 5] = [
        ("budget_profile", &budget_parity),
        ("order", &order_canonical),
        ("rank.profile", &profile_open),
        ("results[].category", &category_test),
        ("results[].context_cut", &cut_deadline),
    ];
    let page = |v: &Value| rendered("q=x", v);
    let refusal = refused_page("q=x");
    let mut bad = unshown_fields("/search", &full, &changes, &[], &refusal, &page);
    // The files mode: a files row instead.
    let mut files = full.clone();
    files["results"] = json!([{"repo": "repoA", "ref": "refs/heads/refA",
        "path": "dirA/pathA", "indexed_commit": "commitA", "match_count": 105,
        "category": "source"}]);
    // The counts mode: canonical, no `rank`, and `order` has one legal
    // value there (`rank` with it is refused, `rank_on_repo_counts_is_refused`).
    let mut counts = full.clone();
    order_canonical(&mut counts);
    counts["results"] = json!([{"repo": "repoA", "ref": "refs/heads/refA",
        "indexed_commit": "commitA", "match_count": 105, "file_count": 111,
        "exact": false}]);
    let counts_ranked = |v: &mut Value| {
        v["order"] = json!("rank");
        v["rank"] = json!({"profile": "strict", "version": "verA"});
    };
    assert_eq!(rendered("q=select%3Arepo+x", &counts).0, 200);
    // `order` is fixed on counts: its other legal value, ranked with its
    // `rank`, must be refused too.
    let counts_changes: [Change<'_>; 2] = [
        ("budget_profile", &budget_parity),
        ("order", &counts_ranked),
    ];
    for (query, answer, changes, fixed) in [
        ("q=select%3Afile+x", &files, &changes[..4], &[][..]),
        (
            "q=select%3Arepo+x",
            &counts,
            &counts_changes[..],
            &["order"][..],
        ),
    ] {
        let page = |v: &Value| rendered(query, v);
        for b in unshown_fields(
            "/search",
            answer,
            changes,
            fixed,
            &refused_page(query),
            &page,
        ) {
            if !bad.contains(&b) {
                bad.push(b);
            }
        }
    }
    assert!(bad.is_empty(), "the honesty rule:\n{}", bad.join("\n"));
}

#[test]
fn page_tool_calls_are_logged_as_ui() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;

    use lanternfish_server::clock::ManualClock;
    use lanternfish_server::query_log::QueryLog;

    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("key");
    std::fs::write(&key, "ab".repeat(32)).unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    let path = dir.path().join("log.jsonl");
    let log =
        Arc::new(QueryLog::open(&path, &key, 1 << 20, Arc::new(ManualClock::fixed())).unwrap());
    let s = serve(core(), tokens(), None, move |cfg| cfg.query_log = Some(log));
    let c = s.sign_in(ALICE);
    assert_eq!(s.get("/search?q=HttpClient", Some(&c), &[]).status, 200);
    // No query, no call, no line.
    assert_eq!(s.get("/search", Some(&c), &[]).status, 200);
    let text = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 1, "{text}");
    assert_eq!(lines[0]["transport"], "ui");
    assert_eq!(lines[0]["tool"], "search_code");
    assert_eq!(lines[0]["args"]["query"], "HttpClient");
    assert!(!text.contains("alice"), "principals are hashed");
}
// ----------------------------------------------- web UI LOW B5

/// B5: the syntax help says that a backslash inside quotes escapes the
/// next character, and how to write a regex instead.
#[test]
fn syntax_help_warns_about_quoted_backslashes() {
    let (status, t) = render(&params(""), Outcome::Empty, &asset_paths(), None, true);
    assert_eq!(status, 200);
    assert!(
        t.contains("<li>Inside quotes, <code>\\</code> escapes the next character: write regex terms unquoted (<code>a\\sb</code>), or double the backslash (<code>\"a\\\\sb\"</code>)</li>"),
        "{t}"
    );
}

/// B5: a query with a backslash inside a quoted value gets a note under
/// the box, whatever the outcome; the intended escapes (`\"`, `\\`) and an
/// unquoted backslash do not.
#[test]
fn quoted_backslash_query_gets_a_note() {
    const NOTE: &str = "This query has a backslash inside quotes.";
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    for (q, note) in [
        ("regex:\"a\\sb\"", true),
        ("\"Http\\wClient\"", true),
        ("foo \"x\\d\" bar", true),
        ("a\\sb", false),
        ("\"a\\\\sb\"", false),
        ("\"say \\\"hi\\\"\"", false),
        ("\\\"a\\sb", false),
        ("HttpClient", false),
    ] {
        let r = s.get(&format!("/search?q={}", enc(q)), Some(&c), &[]);
        let t = r.text();
        assert_eq!(t.contains(NOTE), note, "{q}: {t}");
        assert_eq!(
            lanternfish_server::web::search::quoted_backslash(q),
            note,
            "{q}"
        );
    }
    // On an error page too (an unsupported field after the quoted term).
    let r = s.get(
        &format!("/search?q={}", enc("\"a\\sb\" sym:x")),
        Some(&c),
        &[],
    );
    assert_ne!(r.status, 200, "{}", r.text());
    assert!(r.text().contains(NOTE));
    // The note carries no corpus fact: the same bytes for any principal.
    let ta = s
        .get(&format!("/search?q={}", enc("\"zz\\q\"")), Some(&c), &[])
        .text();
    assert!(ta.contains(&format!(
        "<p class=\"warn\" role=\"note\">{NOTE} Inside quotes, <code>\\</code> escapes the next character, so <code>\"a\\sb\"</code> searches for <code>asb</code>. Write regex terms unquoted, or double the backslash.</p>"
    )));
}

/// A term of a query written for another product (backlog R31): the page
/// shows the tool's refusal, with the detail and the whole hint, rewrite
/// included, and following the rewrite gives a result page.
#[test]
fn a_migrated_term_shows_the_refusal_and_its_rewrite() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    for (q, detail, hint, rewrite) in [
        (
            "before:absolute e",
            "`before:` is not in the query subset",
            "to search for this text, write `\"before:absolute\"`; commit and diff search is \
             not available on this server's tool set; otherwise drop the term \
             (compare_revisions lists the changes between two refs)",
            "\"before:absolute\" e",
        ),
        (
            "Repo:alpha e",
            "`Repo:` is not a field",
            "to search for this text, write `\"Repo:alpha\"`; field names are lower-case, so \
             for the field write `repo:`",
            "\"Repo:alpha\" e",
        ),
        // Backlog R40 (D74): a reserved name in another case.
        (
            "Author:alice e",
            "`Author:` is not in the query subset",
            "to search for this text, write `\"Author:alice\"`; field names are lower-case, \
             and `author:` is not in the query subset either",
            "\"Author:alice\" e",
        ),
    ] {
        let r = s.get(&format!("/search?q={}", enc(q)), Some(&c), &[]);
        assert_eq!(r.status, 400, "{q}: {}", r.text());
        let t = page_text(&r.text());
        assert!(t.contains(detail), "{q}: {t}");
        assert!(t.contains(hint), "{q}: {t}");
        let r = s.get(&format!("/search?q={}", enc(rewrite)), Some(&c), &[]);
        assert_eq!(r.status, 200, "{rewrite}: {}", r.text());
    }
}

/// Each reason context stops (web-ui.md §16.2) is named on the page; the
/// size reason only for a size cut.
#[test]
fn context_cut_reasons_are_named() {
    use lanternfish_server::web::search::{Outcome, render};
    let p = params("q=x");
    for (why, want) in [
        (
            "response_size",
            "to keep the response within its size limit",
        ),
        (
            "unreadable",
            "because this file could not be read again for them",
        ),
        ("deadline", "because the search ran out of time for them"),
    ] {
        let v = json!({
            "complete": true, "truncation_reason": null, "exact_topk": true,
            "order": "canonical", "generation": "g", "snapshot": "s",
            "index_lag_s": null, "perm_as_of": "2026-01-01T00:00:00Z",
            "perm_staleness_s": 0, "perm_source": "static", "skipped": [],
            "results": [{"repo": "r", "ref": "refs/heads/main", "path": "a.txt",
                "indexed_commit": "0123456789abcdef0123456789abcdef01234567",
                "match_count": 1, "lines": [[1, "x"]], "context_cut": why}]
        });
        let (status, t) = render(
            &p,
            Outcome::Ok(&v),
            &lanternfish_server::web::asset_paths(),
            None,
            true,
        );
        assert_eq!(status, 200, "{t}");
        assert!(t.contains(want), "{why}: {t}");
        for (other, w) in [
            ("response_size", "size limit"),
            ("unreadable", "could not be read again"),
            ("deadline", "ran out of time"),
        ] {
            if other != why {
                assert!(!t.contains(w), "{why}: {t}");
            }
        }
    }
}

/// Round 2: a `ctx` that is not 0 to 5 gets the page's own plain refusal,
/// before any call, whatever it is.
#[test]
fn bad_ctx_gets_a_plain_message() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    for v in ["-1", "abc", "9", "1.5", "+2", "99999999999999999999"] {
        let r = s.get(&format!("/search?q=func&ctx={}", enc(v)), Some(&c), &[]);
        assert_eq!(r.status, 400, "{v}");
        let t = r.text();
        assert!(
            t.contains("Context lines must be a whole number from 0 to 5."),
            "{v}: {t}"
        );
        assert!(!t.contains("invalid type"), "{v}: {t}");
        assert!(!t.contains("input schema"), "{v}: {t}");
    }
    for v in ["0", "2", "5"] {
        let r = s.get(&format!("/search?q=func&ctx={v}"), Some(&c), &[]);
        assert_eq!(r.status, 200, "{v}");
    }
}

/// The href of a page's "Next page" link, unescaped.
fn next_link(html: &str) -> Option<String> {
    let pat = "<a rel=\"next\" href=\"";
    let i = html.find(pat)? + pat.len();
    let e = html[i..].find('"')?;
    Some(html[i..i + e].replace("&amp;", "&"))
}

/// Lane `search-cursor`: following "Next page" from the first page shows
/// the groups of the one large-`k` page exactly once and in order, as
/// plain links; every other link starts again from the first page; a
/// stale or another person's link says so and links the first page.
#[test]
fn search_next_pages_cover_the_answer() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let mut paged = 0;
    // Each in canonical order and ranked (ranking design §8.5): a ranked
    // cursor pages the ranked answer, and every link keeps the order.
    for first in [
        "/search?q=HttpClient&k=2&refs=refs%2F**",
        // Rescoped (R107): edge's file at a non-UTF-8 path matches `e`.
        "/search?q=select%3Afile+e+-repo%3A%5Efixtures%2Fedge%24&k=3&refs=refs%2F**",
        "/search?q=func&k=1",
    ]
    .into_iter()
    .flat_map(|f| [f.to_string(), format!("{f}&order=rank")])
    {
        let first = first.as_str();
        let ranked = first.ends_with("&order=rank");
        let whole = s
            .get(&first.replace("&k=", "&k=10000&x="), Some(&c), &[])
            .text();
        assert!(next_link(&whole).is_none(), "{whole}");
        assert!(
            whole.contains("<strong>Complete</strong>"),
            "{first}: {whole}"
        );
        assert_eq!(whole.contains("best k files, ranked ("), ranked, "{first}");
        let want = page_groups(&whole);
        assert!(want.len() > 1, "{first}");
        let mut got = Vec::new();
        let mut u = first.to_string();
        let mut last = String::new();
        for n in 1.. {
            assert!(n < 100, "{first}: no end");
            let r = s.get(&u, Some(&c), &[]);
            assert_eq!(r.status, 200, "{u}");
            let t = r.text();
            got.extend(page_groups(&t));
            if n > 1 {
                assert!(t.contains(">First page</a>"), "{t}");
                assert!(!t.contains(">More results"), "{t}");
            }
            // Every other link starts again from the first page: the
            // next-page link is the only one with a cursor.
            assert_eq!(
                t.matches("cursor=").count(),
                usize::from(next_link(&t).is_some()),
                "{t}"
            );
            assert!(!t.contains("name=\"cursor\""), "{t}");
            // The order link's other choice drops the cursor and keeps k.
            let other = if ranked { "canonical" } else { "rank" };
            assert!(t.contains(&format!("&amp;order={other}\">")), "{u}: {t}");
            match next_link(&t) {
                Some(next) => {
                    assert!(next.starts_with("/search?") && next.contains("cursor=lfc1."));
                    assert_eq!(next.contains("&order=rank&cursor="), ranked, "{next}");
                    last = next.clone();
                    u = next;
                    paged += 1;
                }
                None => break,
            }
        }
        assert_eq!(got, want, "{first}");
        // Bob cannot use alice's link: the tool's refusal, and the way back.
        let b = s.sign_in(BOB);
        let t = s.get(&last, Some(&b), &[]).text();
        assert!(t.contains("This next-page link no longer works"), "{t}");
        assert!(t.contains(">Start again from the first page</a>"), "{t}");
        assert!(page_groups(&t).is_empty(), "{t}");
        // A garbage cursor is the same.
        let g = s
            .get(
                &format!("{first}&cursor=lfc1.AAAAAAAAAAAAAAAAAAAAAA"),
                Some(&c),
                &[],
            )
            .text();
        assert!(g.contains("This next-page link no longer works"), "{g}");
        // The query help page of a later page is the first page's.
        assert!(
            !s.get(&last.replacen("/search", "/explain", 1), Some(&c), &[])
                .text()
                .contains("error code")
        );
    }
    assert!(paged > 3, "{paged}");
}

/// With `[serve.rank] enabled = false` the page offers no order link (it
/// is absent, not broken), and a hand-made `order=rank` gets the tool's
/// refusal with no order link either.
#[test]
fn no_order_link_where_ranking_is_off() {
    use lanternfish_server::clock::ManualClock;
    use lanternfish_server::core::{Core, CoreConfig};
    use lanternfish_server::rank::RankConfig;
    use lanternfish_server::snapshot::StaticSource;
    use std::sync::Arc;
    let core = Core::with_config(
        Arc::new(StaticSource::new(fixture().snap.clone())),
        visibility(),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            rank: RankConfig {
                enabled: false,
                ..RankConfig::default()
            },
            ..Default::default()
        },
    );
    let s = serve(core, tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    for u in [
        "/search?q=HttpClient",
        "/search?q=select%3Afile+e&refs=refs%2F**",
        "/search?q=zzNoSuchTermQq",
    ] {
        let r = s.get(u, Some(&c), &[]);
        assert_eq!(r.status, 200, "{u}");
        let t = r.text();
        assert!(!t.contains("Order:") && !t.contains("order="), "{u}: {t}");
    }
    let r = s.get("/search?q=HttpClient&order=rank", Some(&c), &[]);
    assert_eq!(r.status, 400);
    let t = r.text();
    assert!(
        t.contains("ranked order is not enabled on this server"),
        "{t}"
    );
    assert!(!t.contains("Order:"), "{t}");
}

/// A skip with an empty `param` on a page that is not a history page
/// renders as before S3: the cell is `": "` and the hint (only a history
/// walk's skip, with `walked_until`, drops the prefix; those pages refuse
/// `walked_until` here anyway).
#[test]
fn an_empty_param_skip_renders_as_before_history() {
    let mut e = envelope(json!([row()]));
    e["complete"] = json!(false);
    e["skipped"] = json!([{"reason": "budget", "scope": {"repo": "r/a"},
        "suggested": {"param": "", "hint": "narrow the query"}}]);
    let (st, t) = rendered("q=x", &e);
    assert_eq!(st, 200, "{t}");
    assert!(t.contains("</td><td>: narrow the query</td></tr>"), "{t}");
}

/// R175 (review M1): the quick start's `setup_skipped` entry (view-wide,
/// no scope) is named in words on the search page.
#[test]
fn setup_skipped_is_named_in_words() {
    let mut e = envelope(json!([]));
    e["complete"] = json!(false);
    e["skipped"] = json!([{"reason": "setup_skipped", "count": 2,
        "suggested": {"param": "scope", "hint": "the quick start's scan skipped 2 directories"}}]);
    let (st, t) = rendered("q=x", &e);
    assert_eq!(st, 200, "{t}");
    assert!(
        t.contains("Incomplete: directories skipped at setup"),
        "{t}"
    );
    assert!(
        t.contains("<td>directories skipped at setup (setup_skipped)</td>"),
        "{t}"
    );
}
