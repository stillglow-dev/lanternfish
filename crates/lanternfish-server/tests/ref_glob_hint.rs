//! A ref glob without a namespace (`*`, `release-*`, `!main`) is refused on
//! every surface, and the refusal says what to send instead, in the syntax
//! of that surface. The hint is fixed text: it never repeats the caller's
//! value and never depends on what exists.

#[path = "support/web.rs"]
mod web;

use lanternfish_server::admission::CancelToken;
use lanternfish_server::core::Core;
use lanternfish_server::principal::Principal;
use lanternfish_server::{tools, zoekt_api};
use serde_json::{Value, json};
use web::{ALICE, core, enc, page_text, serve, tokens};

/// Where the value is a `refs` entry (or `list_refs`' `glob`).
const REFS: &str = "start the glob with its namespace (after the `!`, if any): `refs/**` is \
                    every visible branch and tag, `refs/heads/...` or `refs/tags/...` is one \
                    kind, e.g. `refs/heads/release-*`";
/// Where the value is a `rev:` term of the query string.
const REV: &str = "start the glob with its namespace (after the `!`, if any): `rev:refs/**` is \
                   every visible branch and tag, `rev:refs/heads/...` or `rev:refs/tags/...` is \
                   one kind, e.g. `rev:refs/heads/release-*`";
/// `/api/search`, which takes no refs at all.
const API: &str = "drop the rev: term: /api/search always searches every visible, indexed \
                   branch and tag; to choose refs use search_code with refs";

const BARE: [&str; 5] = ["*", "**", "release-*", "!main", "!*-rc*"];

fn call(core: &Core, who: &str, tool: &str, args: &Value) -> Value {
    match tools::call(core, &Principal::user(who), tool, args, CancelToken::new()) {
        Ok(o) => o.structured,
        Err(e) => e.to_json(),
    }
}

fn api(core: &Core, who: &str, q: &str) -> (u16, Value) {
    let body = json!({"Q": q}).to_string();
    let r = zoekt_api::api_search(
        core,
        &Principal::user(who),
        body.as_bytes(),
        CancelToken::new(),
    );
    (r.status, serde_json::from_slice(&r.body).unwrap())
}

/// The same refusal as `/api/search` writes it.
fn api_refusal(code: &str, detail: &str, hint: &str) -> Value {
    json!({"Error": format!("{code}: {detail} ({hint})")})
}

fn refusal(hint: &str) -> Value {
    json!({"error": {"code": "invalid_ref", "detail": "rule: glob_needs_namespace",
                     "hint": hint}})
}

/// Every tool with a `refs` list (or a ref `glob`), with `v` in it.
fn ref_calls(v: &str) -> Vec<(&'static str, Value)> {
    vec![
        ("search_code", json!({"query": "e", "refs": [v]})),
        ("explain_query", json!({"query": "e", "refs": [v]})),
        ("glob", json!({"pattern": "**", "refs": [v]})),
        (
            "where_else",
            json!({"target": {"file": {"repo": "fixtures/alpha", "path": "README.md"}},
                   "refs": [v]}),
        ),
        ("list_refs", json!({"repo": "fixtures/alpha", "glob": v})),
    ]
}

#[test]
fn every_refs_parameter_says_what_to_send() {
    let c = core();
    for v in BARE {
        for (tool, args) in ref_calls(v) {
            assert_eq!(call(&c, "alice", tool, &args), refusal(REFS), "{tool} {v}");
        }
    }
}

#[test]
fn what_the_refs_hint_names_is_accepted() {
    let c = core();
    for v in ["refs/**", "refs/heads/release-*", "!refs/heads/release-*"] {
        assert!(REFS.contains(v.trim_start_matches('!')), "{v}");
        for (tool, args) in ref_calls(v) {
            let r = call(&c, "alice", tool, &args);
            assert!(r.get("error").is_none(), "{tool} {v}: {r}");
        }
    }
}

#[test]
fn the_rev_term_hint_is_in_query_syntax() {
    let c = core();
    for tool in ["search_code", "explain_query"] {
        let ask = |q: &str| call(&c, "alice", tool, &json!({"query": q, "syntax": "zoekt"}));
        for v in ["release-*", "!main", "!*-rc*"] {
            assert_eq!(ask(&format!("rev:{v} e")), refusal(REV), "{tool} {v}");
        }
        // A leading `*` keeps its own code; the hint is the same unless
        // what follows the `*` is a ref with its namespace.
        for v in ["*", "**", "*-rc1", "*!main"] {
            let r = ask(&format!("rev:{v} e"));
            assert_eq!(r["error"]["code"], "unsupported_query", "{r}");
            assert_eq!(r["error"]["detail"], format!("`rev:{v}`"), "{r}");
            if v != "*!main" {
                assert_eq!(r["error"]["hint"], REV, "{r}");
            }
        }
        let r = ask("rev:*refs/heads/x/* e");
        assert!(r.to_string().contains("drop the leading `*`"), "{r}");
        for q in [
            "rev:refs/** e",
            "rev:refs/heads/release-* e",
            "rev:!refs/heads/release-* e",
        ] {
            let r = ask(q);
            assert!(r.get("error").is_none(), "{tool} {q}: {r}");
        }
    }
}

/// `/api/search` refuses `rev:` whatever its value, so its hint must not
/// name a `rev:` that would be refused in turn.
#[test]
fn api_search_does_not_suggest_a_rev_term() {
    let c = core();
    for v in ["release-*", "!main"] {
        let (status, r) = api(&c, "alice", &format!("rev:{v} e"));
        let want = api_refusal("invalid_ref", "rule: glob_needs_namespace", API);
        assert_eq!((status, r), (400, want), "{v}");
    }
    let (status, r) = api(&c, "alice", "rev:* e");
    let want = api_refusal("unsupported_query", "`rev:*`", API);
    assert_eq!((status, r), (400, want));
}

#[test]
fn the_web_pages_show_the_hint() {
    let s = serve(core(), tokens(), None, |_| {});
    let c = s.sign_in(ALICE);
    for (url, hint) in [
        (format!("/search?q=e&refs={}", enc("release-*")), REFS),
        (format!("/explain?q=e&refs={}", enc("release-*")), REFS),
        (format!("/find?q=README&ref={}", enc("release-*")), REFS),
        (format!("/search?q={}", enc("rev:release-* e")), REV),
        (format!("/explain?q={}", enc("rev:release-* e")), REV),
    ] {
        let r = s.get(&url, Some(&c), &[]);
        assert_eq!(r.status, 400, "{url}");
        let t = page_text(&r.text());
        assert!(t.contains("rule: glob_needs_namespace"), "{url}: {t}");
        assert!(t.contains(hint), "{url}: {t}");
    }
}

/// bob may not see alpha's `feature-x` nor the fork. A bare glob over the
/// hidden ref, over a visible one and over none answer alike, for him and
/// for alice, who sees them all, and nothing of the value comes back.
#[test]
fn a_glob_over_hidden_refs_answers_as_one_over_absent_refs() {
    let c = core();
    // The control: the hidden ref exists, and only alice is shown it.
    let list = |who| {
        let a = json!({"repo": "fixtures/alpha", "glob": "refs/heads/feature-*"});
        call(&c, who, "list_refs", &a).to_string()
    };
    assert!(list("alice").contains("refs/heads/feature-x"));
    assert!(!list("bob").contains("refs/heads/feature-x"));

    let all = |who: &str, v: &str| {
        let mut out: Vec<Value> = ref_calls(v)
            .iter()
            .map(|(tool, a)| call(&c, who, tool, a))
            .collect();
        for repo in ["fixtures/alpha", "fixtures/alpha-fork", "fixtures/nope"] {
            let scope = json!({"repos": [repo]});
            out.push(call(
                &c,
                who,
                "search_code",
                &json!({"query": "e", "refs": [v], "scope": scope}),
            ));
            out.push(call(
                &c,
                who,
                "list_refs",
                &json!({"repo": repo, "glob": v}),
            ));
        }
        let q = format!("rev:{v} e");
        out.push(call(
            &c,
            who,
            "search_code",
            &json!({"query": q, "syntax": "zoekt"}),
        ));
        out.push(api(&c, who, &q).1);
        out
    };
    let absent = all("bob", "nosuchref-*");
    for r in &absent {
        assert!(r.to_string().contains("rule: glob_needs_namespace"), "{r}");
        assert!(!r.to_string().contains("nosuchref"), "{r}");
    }
    for who in ["alice", "bob"] {
        for v in ["feature-*", "mai*", "nosuchref-*", "<b>\u{202e}*"] {
            assert_eq!(all(who, v), absent, "{who} {v}");
        }
    }
}
