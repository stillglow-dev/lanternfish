//! Query help `/explain` and its links from `/search` (design `web-ui.md`
//! §17.4, §17.8).
//!
//! - `/explain` sends exactly the `search_code` arguments `/search` sends
//!   for the same URL (a recording caller around the UI transport); no call
//!   without `q` or with a bad `ctx` (also through the query log).
//! - Every field of the answer is shown, except those `view::NOT_SHOWN`
//!   lists for `/explain` with a reason (`every_read_field_is_shown_or_listed`);
//!   "the first 200 of N" and "not reported by this server" (an alt
//!   backend) close the tool's two gaps; the backend is never named.
//! - Scope names link to `/tree` only when they split one way.
//! - `/search` shows "How was this read?" whenever it made a call, and
//!   rewrite links appear only from `canon`'s suggestion for one `refs`.
//! - Hostile queries and refs change no tag.

#[path = "support/alt.rs"]
mod alt;
use web::cached;
use web::fixture_dir;
#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/web.rs"]
mod web;

use std::sync::Arc;
use std::time::Duration;

use lanternfish_server::admission::CancelToken;
use lanternfish_server::alt::{AltBackend, BackendPlan, Found, SearchBackend};
use lanternfish_server::clock::ManualClock;
use lanternfish_server::core::{Ctx, RunOpts, Scope};
use lanternfish_server::error::ToolError;
use lanternfish_server::principal::Principal;
use lanternfish_server::program::Program;
use lanternfish_server::tools;
use lanternfish_server::web::asset_paths;
use lanternfish_server::web::explain::{ExplainView, build, render};
use lanternfish_server::web::search::search_args;
use lanternfish_server::web::url::{SearchParams, decode_query};
use serde_json::{Value, json};
use web::{ALICE, Change, Srv, Tok, core, html_tokens, keys_within, serve, tokens, unshown_fields};

fn params(q: &str) -> SearchParams {
    SearchParams::from_pairs(&decode_query(q).unwrap())
}

fn recorded(
    core: &lanternfish_server::core::Core,
    p: &SearchParams,
) -> (ExplainView, Vec<(String, Value)>) {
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

/// An envelope around `results`, as the tools send it.
fn envelope(results: Value) -> Value {
    json!({
        "complete": true, "truncation_reason": null, "exact_topk": true,
        "order": "canonical", "generation": "g", "snapshot": "t",
        "index_lag_s": 0, "perm_as_of": "2026-01-01T00:00:00Z",
        "perm_staleness_s": 0, "perm_source": "static", "skipped": [],
        "results": results,
    })
}

fn explanation(ref_count: usize, names: Vec<String>, index: bool) -> Value {
    let mut atom = json!({"pattern": "foo", "regex": true, "case_sensitive": false,
                          "effective_regex": "(?i)foo", "positive": true});
    let mut x = json!({
        "syntax": "zoekt", "mode": "matches", "k": 50, "class": "interactive",
        "atoms": [], "scope": {"ref_count": ref_count, "refs": names}, "warnings": [],
    });
    if index {
        atom["grams"] = json!(1);
        atom["full_scan"] = json!(false);
        x["budgets"] = json!({"candidate_bytes": 1, "verify_bytes": 2, "response_bytes": 3});
        x["candidates"] = json!({"docs": 4, "bytes": 5});
    }
    x["atoms"] = json!([atom]);
    x
}

/// The page `render` makes for a canned `explain_query` answer.
fn canned(p: &SearchParams, answer: Value) -> (u16, String) {
    let mut call = |_: &str, _: &Value| -> Result<Value, ToolError> { Ok(answer.clone()) };
    let v = build(&mut call, p);
    render(p, &v, &asset_paths(), Some(("u", "c")))
}

// --------------------------------------------------------------- calls

#[test]
fn explain_sends_exactly_what_search_sends() {
    let c = core();
    for q in [
        "q=HttpClient",
        "q=HttpClient+select%3Afile",
        "q=HttpClient+select%3Arepo",
        "q=client&repo=fixtures%2Falpha&dir=src",
        "q=client&repo=fixtures%2Falpha",
        "q=client&ctx=0",
        "q=client&ctx=5",
        "q=client&lpf=all",
        "q=client&lpf=3&k=7",
        "q=client&refs=main&refs=refs%2Ftags%2F*",
        "q=%22unclosed",
        "q=client&k=many",
    ] {
        let p = params(q);
        let (v, log) = recorded(&c, &p);
        let want = search_args(&p).unwrap();
        assert_eq!(log, vec![("explain_query".to_string(), want)], "{q}");
        assert!(v.page.is_some(), "{q}");
    }
    // No `q`, or the page's own `ctx` refusal: no call.
    for q in ["", "repo=fixtures%2Falpha", "q=x&ctx=99999", "q=x&ctx=a"] {
        let (v, log) = recorded(&c, &params(q));
        assert!(log.is_empty(), "{q}");
        if q.contains("ctx") {
            let f = v.page.unwrap().unwrap_err();
            assert_eq!(f.status, 400, "{q}");
        } else {
            assert!(v.page.is_none(), "{q}");
        }
    }
}

#[test]
fn every_field_is_shown() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let r = s.get("/explain?q=HttpClient+-zzq", Some(&c), &[]);
    assert_eq!(r.status, 200);
    let t = r.text();
    html_tokens(&t);
    for want in [
        "<a href=\"/search?q=HttpClient+-zzq\">Run this search</a>",
        "<dt>Syntax</dt><dd>zoekt</dd>",
        "<dt>Shows</dt><dd>matching lines (matches)</dd>",
        "<dt>How many</dt><dd>the first 50 files</dd>",
        "<dt>Class</dt><dd>interactive</dd>",
        "<div class=\"tscroll\" role=\"region\" aria-label=\"Content terms\" tabindex=\"0\"><table class=\"list terms\">",
        "</tbody></table></div></section>",
        "<td><code>HttpClient</code></td>",
        "<td><code>zzq</code></td>",
        ">included<",
        ">excluded<",
        "What it will search",
        "<a href=\"/tree?repo=fixtures%2Falpha&amp;ref=refs%2Fheads%2Fmain\">fixtures/alpha@refs/heads/main</a>",
        "Candidate files: ",
        "Budgets: ",
        "<strong>Complete</strong>",
        "Query syntax",
    ] {
        assert!(t.contains(want), "{want}\n{t}");
    }
    assert!(t.contains("uses the index") || t.contains("reads every file in scope"));
    // The exhaustive class and the other modes, in words.
    let t = s
        .get("/explain?q=HttpClient+select%3Arepo", Some(&c), &[])
        .text();
    assert!(
        t.contains("counts per repository and ref (repo_counts)"),
        "{t}"
    );
    let t = s
        .get("/explain?q=HttpClient+select%3Afile", Some(&c), &[])
        .text();
    assert!(t.contains("<dd>files (files)</dd>"), "{t}");
    // A names-only query is the tool's refusal, with the summary under it.
    let r = s.get("/explain?q=file%3Amain", Some(&c), &[]);
    assert_eq!(r.status, 400);
    assert!(r.text().contains("invalid_query") && r.text().contains("Query syntax"));
    // A scoped page says what it sent.
    let t = s
        .get(
            "/explain?q=client&repo=fixtures%2Falpha&dir=src",
            Some(&c),
            &[],
        )
        .text();
    assert!(t.contains("Query sent: <code>repo:"), "{t}");
    assert!(
        t.contains("<a class=\"chip-x\" href=\"/explain?q=client\""),
        "{t}"
    );
}

#[test]
fn the_first_200_names_and_a_bad_count() {
    let p = params("q=foo");
    let names: Vec<String> = (0..200)
        .map(|i| format!("h/r{i:03}@refs/heads/main"))
        .collect();
    let (st, t) = canned(&p, envelope(explanation(201, names.clone(), true)));
    assert_eq!(st, 200);
    assert!(
        t.contains("201 refs · the first 200 of 201, in name order, are listed"),
        "{t}"
    );
    let (_, t) = canned(&p, envelope(explanation(200, names.clone(), true)));
    assert!(!t.contains("the first 200"), "{t}");
    // An answer without content terms says so.
    let mut x = explanation(200, names.clone(), true);
    x["atoms"] = json!([]);
    let (_, t) = canned(&p, envelope(x));
    assert!(t.contains("No content terms"), "{t}");
    // More names than refs: not shown in part.
    let (st, t) = canned(&p, envelope(explanation(3, names, true)));
    assert_eq!(st, 500);
    assert!(t.contains("error code <code>internal</code>"), "{t}");
    // An unknown key fails closed too.
    let mut x = explanation(1, vec!["h/a@refs/heads/main".into()], true);
    x["engine"] = json!("z");
    let (st, _) = canned(&p, envelope(x));
    assert_eq!(st, 500);
}

#[test]
fn absent_index_facts_read_not_reported() {
    let p = params("q=foo");
    let (st, t) = canned(
        &p,
        envelope(explanation(1, vec!["h/a@refs/heads/main".into()], false)),
    );
    assert_eq!(st, 200);
    assert!(
        t.contains("Candidate files: not reported by this server."),
        "{t}"
    );
    assert!(t.contains("Budgets: not reported by this server."), "{t}");
    assert!(
        !t.contains("uses the index") && !t.contains("reads every file"),
        "{t}"
    );
}

/// B7 (D83): under `[serve.rank] default_order = "rank"` the query
/// help page's call (no `order`) gets an answer with `rank`; the page is
/// a page, in matches and files mode. An unknown key inside `rank` still
/// fails the page closed.
#[test]
fn default_rank_order_explain_renders() {
    let core = web::ranked_core();
    for q in ["q=HttpClient", "q=select%3Afile+e"] {
        let p = params(q);
        let (v, log) = recorded(&core, &p);
        assert_eq!(log.len(), 1, "{q}");
        assert!(log[0].1.get("order").is_none(), "{q}");
        let answer = tools::call_as(
            &core,
            &Principal::user("alice"),
            "explain_query",
            &log[0].1,
            CancelToken::new(),
            true,
        )
        .unwrap()
        .structured;
        assert!(
            answer["results"]["rank"]["profile"].is_string(),
            "{q}: {answer}"
        );
        let (st, t) = render(&p, &v, &asset_paths(), Some(("u", "c")));
        assert_eq!(st, 200, "{q}\n{t}");
        assert!(!t.contains("Internal error"), "{q}: {t}");
        let mut bad = answer.clone();
        bad["results"]["rank"]["new_rank_field"] = json!(1);
        assert_eq!(canned(&p, bad).0, 500, "{q}");
        // A profile the server does not have.
        let mut bad = answer.clone();
        bad["results"]["rank"]["profile"] = json!("x");
        assert_eq!(canned(&p, bad).0, 500, "{q}");
        // Inside the weight table too: an unknown key, a wrong type, an
        // empty table.
        for (k, v) in [("w_new", json!(1)), ("w_bm25", json!("str"))] {
            let mut bad = answer.clone();
            bad["results"]["rank"]["weights"][k] = v;
            assert_eq!(canned(&p, bad).0, 500, "{q} {k}");
        }
        let mut bad = answer.clone();
        bad["results"]["rank"]["weights"] = json!({});
        assert_eq!(canned(&p, bad).0, 500, "{q} empty weights");
        // Every key of every weight table the binary has is known.
        for v in lanternfish_server::rank::WeightVersion::ALL {
            let mut good = answer.clone();
            good["results"]["rank"]["weights"] = serde_json::to_value(v.table()).unwrap();
            assert_eq!(canned(&p, good).0, 200, "{q} {v:?}");
        }
    }
    let s = serve(web::ranked_core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    for u in ["/explain?q=HttpClient", "/explain?q=select%3Afile+e"] {
        let r = s.get(u, Some(&c), &[]);
        let t = r.text();
        assert_eq!(r.status, 200, "{u}\n{t}");
        assert!(!t.contains("Internal error"), "{u}: {t}");
    }
}

/// The honesty rule on the query help page (rank-ui step 2): every field
/// of a full ranked `explain_query` answer is on the page, except those
/// `view::NOT_SHOWN` lists for `/explain` (and those are not). A real
/// ranked answer's keys are checked to be in it, so a new one fails here.
/// The envelope's `rank`, `before` and `cursor` are not in it: the page
/// does not read them and refuses an answer carrying one (`view::REFUSED`,
/// `every_refused_field_fails_the_page_closed`). The envelope's `order`
/// has one legal value here (canonical; `an_envelope_order_but_canonical_is_refused`).
/// "On the page" is the page's bytes: a field reaching only a link or an
/// attribute counts as shown.
#[test]
fn every_read_field_is_shown_or_listed() {
    use lanternfish_server::rank::WeightVersion;
    let mut weights = serde_json::to_value(WeightVersion::ALL.last().unwrap().table()).unwrap();
    // The two keys the server leaves out at their zero value.
    weights["w_dup"] = json!(301);
    weights["open_corpus"] = json!(false);
    let full = json!({
        "complete": false,
        "truncation_reason": {"kind": "budget", "hint": "hintA"},
        "exact_topk": false,
        "order": "canonical",
        "budget_profile": "eval",
        "generation": "genA",
        "snapshot": "snapA",
        "index_lag_s": 201,
        "perm_as_of": "asofA",
        "perm_staleness_s": 202,
        "perm_source": "srcA",
        "skipped": [{"reason": "reasonA", "scope": {"repo": "srepoA", "ref": "srefA"},
                     "count": 203, "suggested": {"param": "paramA", "hint": "shintA"}}],
        "skipped_hint": "noteA",
        "query_note": "noteQ",
        "results": {
            "syntax": "zoekt", "mode": "matches", "k": 204, "class": "interactive",
            "atoms": [{"pattern": "patA", "regex": true, "case_sensitive": false,
                       "effective_regex": "effA", "positive": true, "grams": 205,
                       "full_scan": false}],
            "scope": {"ref_count": 206, "refs": ["h/a@refs/heads/main"]},
            "budgets": {"candidate_bytes": 207, "verify_bytes": 208, "response_bytes": 209},
            "candidates": {"docs": 210, "bytes": 211},
            "rank": {"profile": "strict", "version": "verA", "d_max": 212, "weights": weights},
            "warnings": ["warnA"],
        },
    });
    // Every key of a real ranked answer is in it, at every level.
    for q in ["q=HttpClient", "q=select%3Afile+e"] {
        let (_, log) = recorded(&web::ranked_core(), &params(q));
        let real = tools::call_as(
            &web::ranked_core(),
            &Principal::user("alice"),
            "explain_query",
            &log[0].1,
            CancelToken::new(),
            true,
        )
        .unwrap()
        .structured;
        assert!(real["results"]["rank"].is_object(), "{q}: {real}");
        keys_within(&real, &full, "");
    }
    let profile_open = |v: &mut Value| v["results"]["rank"]["profile"] = json!("open");
    let budget_parity = |v: &mut Value| v["budget_profile"] = json!("parity");
    // `order` is fixed: its one other legal value must be refused too.
    let order_rank = |v: &mut Value| v["order"] = json!("rank");
    let changes: [Change<'_>; 3] = [
        ("results.rank.profile", &profile_open),
        ("budget_profile", &budget_parity),
        ("order", &order_rank),
    ];
    let p = params("q=HttpClient");
    let page = |v: &Value| canned(&p, v.clone());
    let bad = unshown_fields(
        "/explain",
        &full,
        &changes,
        &["order"],
        &unreadable(&p),
        &page,
    );
    assert!(bad.is_empty(), "the honesty rule:\n{}", bad.join("\n"));
}

/// The unreadable-answer page `canned` gives for `p`.
fn unreadable(p: &SearchParams) -> (u16, String) {
    let mut a = envelope(explanation(1, vec![], true));
    a["results"]["new_field"] = json!(1);
    let r = canned(p, a);
    assert_eq!(r.0, 500);
    r
}

/// Lead, rank-ui review M1: the envelope's `rank`, `before` and `cursor`
/// (`view::REFUSED` for `/explain`) are not read; an answer carrying any
/// of them is the unreadable-answer page, byte for byte.
#[test]
fn every_refused_field_fails_the_page_closed() {
    use lanternfish_server::web::view::REFUSED;
    let p = params("q=foo");
    let mut n = 0;
    for (_, f, _) in REFUSED.iter().filter(|(q, _, _)| *q == "/explain") {
        let mut a = envelope(explanation(1, vec![], true));
        // A skip to carry `walked_until`.
        a["skipped"] = json!([{"reason": "budget", "scope": {"repo": "r/a"},
            "suggested": {"param": "k", "hint": "h"}}]);
        assert_eq!(canned(&p, a.clone()).0, 200);
        let v = match *f {
            "rank" => json!({"profile": "strict", "version": "r2"}),
            "before" => json!(1),
            "history" => json!([{"repo": "r/a", "commits_walked": 1, "commits_in_scope": 2}]),
            "meta" => json!({"merges": "no diff"}),
            "skipped[].walked_until" => json!(1),
            _ => json!("lfc1.x"),
        };
        match f.split_once("[].") {
            Some((list, key)) => a[list][0][key] = v,
            None => a[*f] = v,
        }
        assert_eq!(canned(&p, a), unreadable(&p), "{f}");
        n += 1;
    }
    assert_eq!(n, 6);
}

/// Security review L1: the envelope's own `order` is canonical (explain
/// runs no search); `rank` or any other value is the unreadable page, with
/// or without an envelope `rank`.
#[test]
fn an_envelope_order_but_canonical_is_refused() {
    let p = params("q=foo");
    for o in [json!("rank"), json!("bogus"), json!(null)] {
        let mut a = envelope(explanation(1, vec![], true));
        a["order"] = o.clone();
        assert_eq!(canned(&p, a), unreadable(&p), "{o}");
    }
}

/// Lead, rank-ui review L2: an explicit `order=rank` outside `repo_counts`
/// is answered with `results.rank` (or refused by the tool); an answer
/// without it is the unreadable page, not "Order: canonical". Without
/// `order`, with `order=canonical`, and on `repo_counts`, no `rank` is a
/// page.
#[test]
fn order_rank_without_results_rank_is_refused() {
    let ranked = params("q=foo&order=rank");
    for mode in ["matches", "files"] {
        let mut x = explanation(1, vec![], true);
        x["mode"] = json!(mode);
        assert_eq!(
            canned(&ranked, envelope(x.clone())),
            unreadable(&ranked),
            "{mode}"
        );
        for q in ["q=foo", "q=foo&order=canonical"] {
            let (st, t) = canned(&params(q), envelope(x.clone()));
            assert_eq!(st, 200, "{q} {mode}: {t}");
            assert!(t.contains("<dt>Order</dt><dd>canonical</dd>"), "{t}");
        }
    }
    let mut x = explanation(1, vec![], true);
    x["mode"] = json!("repo_counts");
    assert_eq!(canned(&ranked, envelope(x)).0, 200);
    // The server never answers so: the real ranked answer has it.
    let (v, _) = recorded(&core(), &ranked);
    let (st, t) = render(&ranked, &v, &asset_paths(), Some(("u", "c")));
    assert_eq!(st, 200, "{t}");
    assert!(t.contains("<dt>Order</dt><dd>ranked ("), "{t}");
}

/// The design wording (rank-ui review): under a table whose BM25 reads the
/// open corpus, `avgdl` says it orders strict only; under one that does
/// not, the number alone. The text depends on the table, not the profile:
/// the same under both.
#[test]
fn the_weights_fact_says_whose_avgdl() {
    let gloss = "(strict; open uses the corpus's own)";
    for v in lanternfish_server::rank::WeightVersion::ALL {
        let table = serde_json::to_value(v.table()).unwrap();
        let avgdl = table["avgdl"].as_u64().unwrap();
        let open_corpus = table["open_corpus"].as_bool().unwrap_or(false);
        for profile in ["strict", "open"] {
            let mut x = explanation(1, vec![], true);
            x["rank"] =
                json!({"profile": profile, "version": "r", "d_max": 1, "weights": table.clone()});
            let (st, t) = canned(&params("q=foo"), envelope(x));
            assert_eq!(st, 200, "{v:?} {profile}: {t}");
            let with = format!("avgdl {avgdl} {gloss}");
            let without = format!("avgdl {avgdl} · ");
            if open_corpus {
                assert!(t.contains(&with), "{v:?} {profile}: {t}");
            } else {
                assert!(
                    t.contains(&without) && !t.contains(gloss),
                    "{v:?} {profile}: {t}"
                );
            }
        }
    }
    // Both kinds of table are exercised.
    let kinds: std::collections::BTreeSet<bool> = lanternfish_server::rank::WeightVersion::ALL
        .iter()
        .map(|v| serde_json::to_value(v.table()).unwrap()["open_corpus"] == json!(true))
        .collect();
    assert_eq!(kinds.len(), 2);
}

/// The rank versions on the query help page (the Order fact's and the
/// weight table's own) are text, escaped; the Weights fact and the grams
/// column change no tag whatever the values.
#[test]
fn the_order_fact_escapes_the_version() {
    let answer = |version: &str, table: &str, n: u64| {
        let mut x = explanation(1, vec!["h/a@refs/heads/main".into()], true);
        x["atoms"][0]["grams"] = json!(n);
        let mut weights =
            serde_json::to_value(lanternfish_server::rank::WeightVersion::ALL[0].table()).unwrap();
        weights["w_dup"] = json!(n);
        weights["version"] = json!(table);
        weights["w_bm25"] = json!(n);
        x["rank"] = json!({"profile": "open", "version": version, "d_max": n, "weights": weights});
        envelope(x)
    };
    let (st, benign) = canned(&params("q=foo"), answer("r2", "r2", 1));
    assert_eq!(st, 200, "{benign}");
    assert!(benign.contains("<th scope=\"col\">grams</th>"), "{benign}");
    assert!(
        benign.contains("<dt>Weights</dt><dd>table r2 · d_max 1 · "),
        "{benign}"
    );
    for s in ["<b>\"&'", "</dd><script>", "\u{202E}x"] {
        let (st, t) = canned(&params("q=foo"), answer(s, s, u64::MAX));
        assert_eq!(st, 200, "{t}");
        assert!(!t.contains("<b>\"") && !t.contains("<script>"), "{t}");
        assert!(!t.contains('\u{202E}'), "{s:?}");
        assert_eq!(strip_ph(&t), strip_ph(&benign), "{s:?}");
    }
    let (_, t) = canned(&params("q=foo"), answer("<b>\"&'", "r2", 1));
    assert!(
        t.contains("<dt>Order</dt><dd>ranked (open profile, weights &lt;b&gt;"),
        "{t}"
    );
}

/// The explain tie (rank-ui design): `results.rank` on
/// `repo_counts` is refused with exactly the page an unreadable answer
/// gets.
#[test]
fn rank_on_repo_counts_is_refused() {
    let unreadable = {
        let mut a = envelope(explanation(1, vec![], true));
        a["results"]["new_field"] = json!(1);
        canned(&params("q=foo"), a)
    };
    assert_eq!(unreadable.0, 500);
    let mut x = explanation(1, vec![], true);
    x["mode"] = json!("repo_counts");
    let mut weights =
        serde_json::to_value(lanternfish_server::rank::WeightVersion::ALL[0].table()).unwrap();
    weights["w_dup"] = json!(0);
    x["rank"] = json!({"profile": "strict", "version": "r2", "d_max": 1, "weights": weights});
    assert_eq!(canned(&params("q=foo"), envelope(x)), unreadable);
}

/// The other way: `repo_counts` without `rank`, and `rank` on `matches` and
/// `files`, are pages.
#[test]
fn rank_off_repo_counts_is_shown() {
    let mut x = explanation(1, vec![], true);
    x["mode"] = json!("repo_counts");
    let (st, t) = canned(&params("q=foo"), envelope(x));
    assert_eq!(st, 200, "{t}");
    assert!(!t.contains("<dt>Order</dt>"), "{t}");
    for mode in ["matches", "files"] {
        let mut x = explanation(1, vec![], true);
        x["mode"] = json!(mode);
        let mut weights =
            serde_json::to_value(lanternfish_server::rank::WeightVersion::ALL[0].table()).unwrap();
        weights["w_dup"] = json!(0);
        x["rank"] = json!({"profile": "strict", "version": "r2", "d_max": 1, "weights": weights});
        let (st, t) = canned(&params("q=foo"), envelope(x));
        assert_eq!(st, 200, "{mode}: {t}");
        assert!(t.contains("<dt>Weights</dt>"), "{mode}: {t}");
    }
}

/// The help page's own form carries `order`; the server checks it as for
/// any request: a bad value is the tool's refusal, the same error block as
/// `/search` shows for it.
#[test]
fn the_form_order_is_checked_like_any_request() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let block = |t: &str| {
        let a = t
            .find("<section class=\"error\"")
            .unwrap_or_else(|| panic!("{t}"));
        t[a..a + t[a..].find("</section>").unwrap()].to_string()
    };
    for o in ["bogus", "RANK", "rank%20"] {
        let e = s.get(&format!("/explain?q=foo&order={o}"), Some(&c), &[]);
        let r = s.get(&format!("/search?q=foo&order={o}"), Some(&c), &[]);
        assert_eq!(e.status, 400, "{o}: {}", e.text());
        assert_eq!(e.status, r.status, "{o}");
        assert_eq!(block(&e.text()), block(&r.text()), "{o}");
    }
}

/// `view::WeightsV` is `rank::Weights`, field for field: the
/// destructuring and the struct literal below name every field of each
/// with no `..`, so either type gaining or losing a field fails to
/// compile; and every table the binary has reads back as itself.
#[test]
fn the_weights_mirror_is_the_server_table() {
    use lanternfish_server::rank::{WeightVersion, Weights};
    use lanternfish_server::web::view::WeightsV;
    for v in WeightVersion::ALL {
        let t = v.table();
        let Weights {
            version,
            w_intr,
            w_bm25,
            w_word,
            w_case,
            w_def,
            w_file,
            w_path,
            w_src,
            w_test,
            w_docs,
            w_defref,
            w_depth,
            w_rec,
            k1,
            b,
            avgdl,
            dl_cap,
            depth_cap,
            span_lines,
            long_line,
            marker_window,
            w_dup,
            open_corpus,
        } = t;
        let want = WeightsV {
            version: version.to_string(),
            w_intr,
            w_bm25,
            w_word,
            w_case,
            w_def,
            w_file,
            w_path,
            w_src,
            w_test,
            w_docs,
            w_defref,
            w_depth,
            w_rec,
            k1,
            b,
            avgdl,
            dl_cap,
            depth_cap,
            span_lines: span_lines as u64,
            long_line: long_line as u64,
            marker_window: marker_window as u64,
            w_dup,
            open_corpus,
        };
        let got: WeightsV = serde_json::from_value(serde_json::to_value(t).unwrap()).unwrap();
        assert_eq!(got, want, "{v:?}");
    }
}

#[test]
fn scope_names_link_only_when_they_split_one_way() {
    let p = params("q=foo");
    let names = vec![
        "h/plain@refs/heads/main".to_string(),
        "h/x@refs/y@refs/heads/main".to_string(),
        "h/at@b@refs/tags/v1".to_string(),
    ];
    let (_, t) = canned(&p, envelope(explanation(3, names, true)));
    assert!(
        t.contains("<li><a href=\"/tree?repo=h%2Fplain&amp;ref=refs%2Fheads%2Fmain\">h/plain@refs/heads/main</a></li>"),
        "{t}"
    );
    assert!(t.contains("<li>h/x@refs/y@refs/heads/main</li>"), "{t}");
    assert!(
        t.contains("<li><a href=\"/tree?repo=h%2Fat%40b&amp;ref=refs%2Ftags%2Fv1\">"),
        "{t}"
    );
}

/// A repo id holding `@refs/`, served end to end: plain text, not a link.
#[test]
fn a_repo_id_holding_at_refs_is_plain_text() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let files = |s: &str| -> corpus::Files { vec![("a.txt", format!("needle {s}\n"))] };
    let m = corpus::make_corpus(
        &dir.path().join("m"),
        "t",
        vec![
            ("h/x@refs/y", "main", vec![("main", files("x"))]),
            ("h/plain", "main", vec![("main", files("p"))]),
        ],
    );
    let snap = corpus::build_index(&m, &dir.path().join("idx"));
    let s = serve(web::all_visible_core(&snap), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let t = s.get("/explain?q=needle", Some(&c), &[]).text();
    assert!(t.contains("<li>h/x@refs/y@refs/heads/main</li>"), "{t}");
    assert!(
        t.contains("<li><a href=\"/tree?repo=h%2Fplain&amp;ref=refs%2Fheads%2Fmain\">"),
        "{t}"
    );
}

// --------------------------------------------------------- alt backend

/// A backend that finds nothing; its name must never reach a page.
#[derive(Debug)]
struct Quiet {
    pins: Vec<(String, String, String)>,
}

impl SearchBackend for Quiet {
    fn name(&self) -> &'static str {
        "quietengine"
    }
    fn served_refs(&self) -> Vec<(String, String, String)> {
        self.pins.clone()
    }
    fn identity_config(&self) -> serde_json::Map<String, Value> {
        serde_json::Map::new()
    }
    fn find(
        &self,
        _: &Ctx,
        _: &Program,
        _: &Scope,
        _: &RunOpts,
        _: Duration,
    ) -> Result<Found, ToolError> {
        Ok(Found::default())
    }
    fn explain(
        &self,
        _: &Ctx,
        _: &Program,
        _: &Scope,
        _: Duration,
    ) -> Result<BackendPlan, ToolError> {
        Ok(BackendPlan {
            name: "quietengine",
            note: "quietengine plan".into(),
            ..Default::default()
        })
    }
}

#[test]
fn an_alt_backend_page_says_not_reported_and_names_no_engine() {
    let f = alt::fixture();
    let pins = alt::native_core(&f.snap).catalog_pins();
    let (core, _) = alt::alt_core(&f.snap, AltBackend::new(Arc::new(Quiet { pins })));
    let s = serve(core, tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let r = s.get("/explain?q=HttpClient", Some(&c), &[]);
    assert_eq!(r.status, 200, "{}", r.text());
    let t = r.text();
    assert!(
        t.contains("Candidate files: not reported by this server."),
        "{t}"
    );
    assert!(t.contains("Budgets: not reported by this server."), "{t}");
    assert!(!t.to_lowercase().contains("quietengine"), "{t}");
    assert!(!t.contains("zoekt</dd>") || t.contains("<dt>Syntax</dt><dd>zoekt</dd>"));
    // Ranking is refused on an alt backend (ranking design §8.7): /search
    // offers no order link, and a hand-made `order=rank` is the tool's
    // refusal, with none either.
    let r = s.get("/search?q=HttpClient", Some(&c), &[]);
    assert_eq!(r.status, 200, "{}", r.text());
    assert!(!r.text().contains("Order:"), "{}", r.text());
    let r = s.get("/search?q=HttpClient&order=rank", Some(&c), &[]);
    assert_eq!(r.status, 400, "{}", r.text());
    let t = r.text();
    assert!(t.contains("not available on this server"), "{t}");
    assert!(
        !t.contains("Order:") && !t.to_lowercase().contains("quietengine"),
        "{t}"
    );
}

// ------------------------------------------------------ /search links

#[test]
fn search_links_explain_whenever_it_made_a_call() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let link = |u: &str| format!("<a class=\"explainlink\" href=\"{u}\">How was this read?</a>");
    // Results.
    let t = s.get("/search?q=HttpClient&k=3", Some(&c), &[]).text();
    assert!(t.contains(&link("/explain?q=HttpClient&amp;k=3")), "{t}");
    // Zero results.
    let t = s.get("/search?q=zzNoSuchTermQq", Some(&c), &[]).text();
    assert!(
        t.contains(&format!(
            "<p class=\"empty\">No results. {}</p>",
            link("/explain?q=zzNoSuchTermQq")
        )),
        "{t}"
    );
    // A refusal (a query-string error).
    let r = s.get("/search?q=%22unclosed", Some(&c), &[]);
    assert!(r.status >= 400);
    assert!(
        r.text().contains(&link("/explain?q=%22unclosed")),
        "{}",
        r.text()
    );
    // No call, no link: an empty box, and the page's own `ctx` refusal.
    for u in [
        "/search",
        "/search?q=x&ctx=99999",
        "/search?repo=fixtures%2Falpha",
    ] {
        let t = s.get(u, Some(&c), &[]).text();
        assert!(!t.contains("How was this read?"), "{u}: {t}");
    }
    // The link's target answers.
    assert_eq!(
        s.get("/explain?q=HttpClient&k=3", Some(&c), &[]).status,
        200
    );
}

#[test]
fn rewrite_links_only_from_canon() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let try_ = |href: &str| {
        format!("<p class=\"rewrite\"><a href=\"{href}\">Try <code>HEAD</code></a></p>")
    };
    for (u, want) in [
        (
            "/search?q=client&refs=%40",
            Some("/search?q=client&amp;refs=HEAD"),
        ),
        (
            "/explain?q=client&refs=%40",
            Some("/explain?q=client&amp;refs=HEAD"),
        ),
        ("/search?q=client&refs=%40&refs=main", None),
        ("/explain?q=client&refs=%40&refs=main", None),
        ("/search?q=client&refs=%21%40", None),
        ("/search?q=%22unclosed", None),
        ("/explain?q=%22unclosed", None),
    ] {
        let r = s.get(u, Some(&c), &[]);
        let t = r.text();
        assert!(r.status >= 400, "{u}: {}", r.status);
        match want {
            Some(h) => {
                assert!(t.contains(&try_(h)), "{u}: {t}");
                let follow = web::unescape(h);
                assert_eq!(s.get(&follow, Some(&c), &[]).status, 200, "{follow}");
            }
            None => assert!(!t.contains("class=\"rewrite\""), "{u}: {t}"),
        }
    }
    // A refusal on /explain keeps the syntax summary under it.
    assert!(
        s.get("/explain?q=%22unclosed", Some(&c), &[])
            .text()
            .contains("Query syntax")
    );
}

// ----------------------------------------------------------- query log

#[test]
fn explain_logs_one_ui_line_per_call_and_none_without() {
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
    let lines = || -> Vec<(String, String)> {
        std::fs::read_to_string(&path)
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
    };
    let mut n = lines().len();
    for (u, want) in [
        ("/explain", vec![]),
        ("/explain?q=x&ctx=bad", vec![]),
        ("/explain?q=HttpClient", vec!["explain_query"]),
        ("/explain?q=%22unclosed", vec!["explain_query"]),
        ("/search?q=HttpClient", vec!["search_code"]),
    ] {
        s.get(u, Some(&c), &[]);
        let all = lines();
        let got: Vec<(String, String)> = all[n..].to_vec();
        let want: Vec<(String, String)> = want
            .iter()
            .map(|t| ("ui".to_string(), t.to_string()))
            .collect();
        assert_eq!(got, want, "{u}");
        n = all.len();
    }
}

// ------------------------------------------------------------ escaping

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
fn hostile_queries_and_refs_change_no_tag() {
    let s: Srv = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    let page = |q: &str, refs: &str| {
        let u = format!("/explain?q={}&refs={}", web::enc(q), web::enc(refs));
        let r = s.get(&u, Some(&c), &[]);
        (r.status, r.text())
    };
    // One quoted literal atom each: the same structure.
    let (sb, benign) = page("\"plainterm\"", "main");
    assert_eq!(sb, 200, "{benign}");
    for (q, refs) in [
        ("\"<b>x'&y</b>\"", "main"),
        ("\"\u{202E}evil\"", "main"),
        ("\"</table><script>\"", "main"),
    ] {
        let (st, t) = page(q, refs);
        assert_eq!(st, 200, "{q:?}");
        assert_eq!(strip_ph(&t), strip_ph(&benign), "{q:?}");
        assert!(!t.contains('\u{202E}'), "{q:?}: no raw bidi control");
    }
    // Refused refs: the same error page whatever the name.
    let (_, benign) = page("x", "bad..ref");
    for refs in ["<b>..x", "\u{202E}..x", "\"'..&"] {
        let (st, t) = page("x", refs);
        assert!(st >= 400, "{refs:?}");
        assert_eq!(strip_ph(&t), strip_ph(&benign), "{refs:?}");
    }
    // A refused `order` (rank-ui step 2): it rides in the page's own form
    // and in its links, escaped; the same page whatever the value.
    let page = |o: &str| {
        let u = format!("/explain?q=x&order={}", web::enc(o));
        let r = s.get(&u, Some(&c), &[]);
        (r.status, r.text())
    };
    let (sb, benign) = page("bogus");
    assert!(sb >= 400, "{benign}");
    for o in ["<b>x'&y</b>", "\u{202E}evil", "\"><script>", "a\"b"] {
        let (st, t) = page(o);
        assert_eq!(st, sb, "{o:?}");
        assert_eq!(strip_ph(&t), strip_ph(&benign), "{o:?}");
        assert!(!t.contains('\u{202E}') && !t.contains("<b>x"), "{o:?}");
    }
}

#[test]
fn the_page_has_its_own_explain_form() {
    // The header's box runs a search; /explain needs its own GET form.
    let p = params("");
    let (st, t) = render(
        &p,
        &ExplainView { page: None },
        &asset_paths(),
        Some(("u", "c")),
    );
    assert_eq!(st, 200);
    assert!(
        t.contains("<form class=\"findform explainform\" method=\"get\" action=\"/explain\""),
        "{t}"
    );
    assert!(t.contains("<input id=\"eq\" name=\"q\""), "{t}");
    assert!(!t.contains("box above"), "{t}");
    assert!(t.contains("box under the heading"), "{t}");
    // With a query and a scope: the box holds the query and the scope
    // rides along as hidden inputs, in url.rs order.
    // `order` too (rank-ui step 2): re-explaining keeps the order asked.
    let p =
        params("q=foo&repo=fixtures%2Falpha&dir=src&k=7&refs=a&refs=b&lpf=all&ctx=2&order=rank");
    let mut call = |_: &str, _: &Value| -> Result<Value, ToolError> {
        Ok(envelope(explanation(
            1,
            vec!["h/a@refs/heads/main".into()],
            false,
        )))
    };
    let v = build(&mut call, &p);
    let (_, t) = render(&p, &v, &asset_paths(), Some(("u", "c")));
    let a = t.find("<form class=\"findform explainform\"").unwrap();
    let form = &t[a..a + t[a..].find("</form>").unwrap()];
    assert!(
        form.contains(
            "name=\"q\" type=\"search\" autocomplete=\"off\" spellcheck=\"false\" value=\"foo\">"
        ),
        "{form}"
    );
    let names: Vec<&str> = form
        .match_indices("<input type=\"hidden\" name=\"")
        .map(|(i, m)| {
            let r = &form[i + m.len()..];
            &r[..r.find('"').unwrap()]
        })
        .collect();
    assert_eq!(
        names,
        ["repo", "dir", "k", "refs", "refs", "lpf", "ctx", "order"],
        "{form}"
    );
    // A submission of that form is a GET /explain with the same values.
    let back =
        params("q=foo&repo=fixtures%2Falpha&dir=src&k=7&refs=a&refs=b&lpf=all&ctx=2&order=rank");
    assert_eq!(back.url(), p.url());
    assert!(
        form.contains("<button type=\"submit\">Explain</button>"),
        "{form}"
    );
}
