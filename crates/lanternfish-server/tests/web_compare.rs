//! The compare route through a signed-in HTTP session (R20, threat-model
//! U23): the tree link, pinned file patches, paging and budgets; hidden
//! refs and commits answered exactly as absent ones; hostile strings in
//! every field of a canned answer rendered as text.
#[path = "support/history_web.rs"]
mod history_web;
#[path = "support/web.rs"]
mod web;

use history_web::{REPO_Q, built, git_out, history_core};
use lanternfish_core::fixtures::history::Hidden;
use lanternfish_server::admission::Budgets;
use lanternfish_server::clock::ManualClock;
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::snapshot::StaticSource;
use lanternfish_server::web::asset_paths;
use lanternfish_server::web::compare::render;
use lanternfish_server::web::history::Outcome;
use serde_json::{Value, json};
use std::sync::Arc;

#[test]
fn tree_to_file_diff_pins_both_revisions() {
    let srv = web::serve(web::core(), web::tokens(), None, |_| {});
    let cookie = srv.sign_in(web::ALICE);
    let get = |u: &str| srv.get(u, Some(&cookie), &[]);
    let form = get("/compare?base=topic%E2%80%AEname");
    assert!(form.text().contains("value=\"topic&#x202E;name\""));
    let tree = get("/tree?repo=fixtures%2Falpha&ref=feature-x");
    let entry = web::urls(&tree.text())
        .into_iter()
        .find(|u| u.starts_with("/compare?"))
        .unwrap();
    assert!(entry.contains("head=refs%2Fheads%2Ffeature-x"));
    assert!(get(&entry).text().contains("Base revision"));
    let listing = get("/compare?repo=fixtures%2Falpha&base=main&head=feature-x");
    assert_eq!(listing.status, 200, "{}", listing.text());
    let patch = web::urls(&listing.text())
        .into_iter()
        .find(|u| u.ends_with("&path=src%2Ffeature_x.go"))
        .unwrap();
    let repo = web::fixture().manifest.repo("fixtures/alpha").unwrap();
    for (param, rf) in [
        ("base", "refs/heads/main"),
        ("head", "refs/heads/feature-x"),
    ] {
        let pin = &repo.refs.iter().find(|r| r.name == rf).unwrap().commit;
        assert!(patch.contains(&format!("{param}={pin}")), "{patch}");
    }
    let file = get(&patch);
    assert_eq!(file.status, 200, "{}", file.text());
    assert!(
        file.text().contains("\n+func featureXHandler")
            && file.text().contains("All changed files")
    );
    let absent = get("/compare?repo=fixtures%2Falpha&base=main&head=feature-x&path=no-such-file");
    assert!(absent.text().contains("No changed files match"));
    let denied = srv.get(&patch, Some(&srv.sign_in(web::BOB)), &[]);
    assert_eq!(denied.status, 404);
    assert!(!denied.text().contains("+func featureXHandler"));
    let out = srv.get(&patch, None, &[]);
    assert_eq!(out.status, 303);
    assert!(
        out.header("location")
            .unwrap()
            .starts_with("/login?return_to=%2Fcompare")
    );
}

#[test]
fn follows_a_bounded_list_and_reports_an_incomplete_patch() {
    let core = Core::with_config(
        Arc::new(StaticSource::new(web::fixture().snap.clone())),
        web::visibility(),
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            budgets: Budgets {
                response_bytes: 1,
                ..Budgets::default()
            },
            ..Default::default()
        },
    );
    let srv = web::serve(core, web::tokens(), None, |_| {});
    let cookie = srv.sign_in(web::ALICE);
    let get = |u: &str| srv.get(u, Some(&cookie), &[]);
    let list = get("/compare?repo=fixtures%2Falpha&base=v0.9&head=feature-x");
    assert_eq!(list.status, 200);
    let next = web::urls(&list.text())
        .into_iter()
        .find(|u| u.starts_with("/compare?") && u.contains("&cursor="))
        .unwrap();
    assert!(list.text().contains("Incomplete"));
    let last = get(&next);
    assert_eq!(last.status, 200);
    assert!(
        !web::urls(&last.text())
            .iter()
            .any(|u| u.contains("&cursor="))
    );
    let patch = get("/compare?repo=fixtures%2Falpha&base=v0.9&head=feature-x&path=src%2Fmain.go");
    assert_eq!(patch.status, 200);
    assert!(
        patch.text().contains("Patch unavailable (budget)") && patch.text().contains("Incomplete"),
        "{}",
        patch.text()
    );
}

/// A full commit id no fixture variant holds.
const ABSENT: &str = "0123456789abcdef0123456789abcdef01234567";

/// Hidden refs and unusable ids (a hidden commit, the unreachable
/// `forge_target`, an annotated tag object, a tree, a blob, an uppercase
/// hidden id) answer bob exactly as a ref or id that does not exist: the
/// same status and the same bytes once his own input is replaced, in
/// either slot, with or without a file, under every hidden variant.
#[test]
fn compare_pages_answer_hidden_as_absent() {
    for v in [
        Hidden::None,
        Hidden::Base,
        Hidden::Added,
        Hidden::HiddenHead,
        Hidden::Grafts,
        Hidden::Replace,
    ] {
        let b = built(v, matches!(v, Hidden::Added));
        let s = web::serve(
            history_core(&b.snap, false, true),
            web::tokens(),
            None,
            |_| {},
        );
        let c = s.sign_in(web::BOB);
        let get = |u: &str| {
            let r = s.get(u, Some(&c), &[]);
            (r.status, web::mask_csrf(&r.text()))
        };
        let url = |slot: &str, value: &str, file: bool| {
            let other = if slot == "base" { "head" } else { "base" };
            let file = if file { "&path=src%2Fb.rs" } else { "" };
            format!(
                "/compare?repo={REPO_Q}&{other}=main&{slot}={}{file}",
                web::enc(value)
            )
        };
        let fx = &b.fx;
        let mut ids = vec![
            git_out(
                &fx.git_dir,
                &["rev-parse", &format!("{}^{{tree}}", fx.main)],
            ),
            git_out(
                &fx.git_dir,
                &["rev-parse", &format!("{}:src/b.rs", fx.main)],
            ),
        ];
        for name in ["hidden", "hidden2", "forge_target"] {
            if let Some(id) = fx.commits.get(name) {
                ids.push(id.clone());
                ids.push(id.to_ascii_uppercase());
            }
        }
        if matches!(v, Hidden::Added) {
            ids.push(git_out(
                &fx.git_dir,
                &["rev-parse", "refs/tags/hidden-annotated"],
            ));
        }
        // The comparison can tell: alice, who sees the hidden branch,
        // gets its changes.
        if fx.commits.contains_key("hidden") {
            let a = s.sign_in(web::ALICE);
            let r = s.get(&url("base", "hidden", false), Some(&a), &[]);
            assert_eq!(r.status, 200, "{v:?}: {}", r.text());
        }
        for slot in ["base", "head"] {
            for file in [false, true] {
                let absent = get(&url(slot, ABSENT, file));
                assert_eq!(absent.0, 404, "{v:?} {slot}: {}", absent.1);
                for id in &ids {
                    let hidden = get(&url(slot, id, file));
                    let mine = hidden
                        .1
                        .replace(id.as_str(), ABSENT)
                        .replace(&id.to_ascii_lowercase(), ABSENT);
                    assert_eq!((hidden.0, mine), absent, "{v:?} {slot} {id} file={file}");
                }
                for (shown, nope) in [
                    ("hidden", "nope"),
                    ("refs/heads/hidden", "refs/heads/nope"),
                    ("hidden2", "nope"),
                    ("forge-target", "nope"),
                    ("refs/tags/hidden-annotated", "refs/tags/nope"),
                ] {
                    let hidden = get(&url(slot, shown, file));
                    let absent = get(&url(slot, nope, file));
                    assert_eq!(absent.0, 404, "{v:?} {slot} {nope}");
                    let own = |t: &str, r: &str| {
                        t.replace(&format!("&quot;{r}&quot;"), "&quot;R&quot;")
                            .replace(&format!("value=\"{r}\""), "value=\"R\"")
                    };
                    assert_eq!(
                        (hidden.0, own(&hidden.1, shown)),
                        (absent.0, own(&absent.1, nope)),
                        "{v:?} {slot} {shown} file={file}"
                    );
                }
            }
        }
    }
}

/// Hostile strings a repository name, ref, path, mode, blob, patch,
/// reason, skip or hint may hold.
const HOSTILE: [&str; 6] = [
    "</td></tr><script>alert(1)</script>",
    "\"><img src=x onerror=alert(2)>",
    "' onmouseover='alert(3)",
    "a\u{202E}gnp.exe\u{200B}b",
    "&lt;already&gt; & <b>bold</b>",
    "javascript:alert(4)",
];

/// No markup but the page's own (as `web_history::assert_inert`).
fn assert_inert(html: &str, what: &str) {
    let mut scripts = 0;
    let mut imgs = 0;
    for t in web::html_tokens(html) {
        if let web::Tok::Open(name, attrs) = t {
            scripts += usize::from(name == "script");
            imgs += usize::from(name == "img");
            for (k, v) in attrs {
                assert!(!k.starts_with("on"), "{what}: attribute {k}");
                if k == "href" {
                    assert!(v.starts_with('/') || v.starts_with('#'), "{what}: href {v}");
                }
            }
        }
    }
    assert_eq!((scripts, imgs), (1, 1), "{what}");
    for bad in ["<script>alert", "<img src=x", "<b>bold"] {
        assert!(!html.contains(bad), "{what}: {bad}");
    }
}

fn pairs(q: &[(&str, &str)]) -> Vec<(String, String)> {
    q.iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

fn canned(x: &str, results: Value) -> Value {
    json!({
        "complete": false,
        "truncation_reason": {"kind": "budget", "hint": x},
        "exact_topk": true, "order": "canonical",
        "generation": "g", "snapshot": "lfs1.x", "index_lag_s": null,
        "perm_as_of": "2026-01-01T00:00:00Z", "perm_staleness_s": 0, "perm_source": "static",
        "skipped": [{"reason": x, "scope": {"repo": x, "ref": x}, "count": 1,
                     "suggested": {"param": x, "hint": x}}],
        "skipped_hint": x,
        "results": results,
    })
}

/// Every string field of a canned answer, and the request, hostile: the
/// list, the file view, the error and the form add no markup, a patch
/// keeps its line breaks, bidi controls are marked placeholders, and a
/// shortened patch says so.
#[test]
fn hostile_strings_in_every_field_render_as_text() {
    let a = asset_paths();
    let base = "1".repeat(40);
    let head = "2".repeat(40);
    for x in HOSTILE {
        let rf = format!("refs/heads/{x}");
        let side = |commit: &str, named: bool| {
            if named {
                json!({"commit": commit, "ref": rf})
            } else {
                json!({"commit": commit})
            }
        };
        let row = |patch: Value, reason: Value| {
            json!({"path": x, "status": "M", "kind": "file", "old_mode": x, "new_mode": x,
                   "old_blob": x, "new_blob": x, "patch": patch, "reason": reason,
                   "cut_lines": 3, "cut_line_bytes": 2})
        };
        let results = |rows: Vec<Value>, cursor: Value| {
            json!({"repo": x, "base": side(&base, true), "head": side(&head, false),
                   "changes": rows, "change_count": 2, "cursor": cursor})
        };
        let q = [("repo", x), ("base", x), ("head", head.as_str())];
        // The list: a hostile path links to its file, a hostile cursor
        // to the next page.
        let list = canned(x, results(vec![row(json!(null), json!(null))], json!(x)));
        let (st, t) = render(&pairs(&q), Outcome::Ok(&list), &a, Some((x, x)));
        assert_eq!(st, 200, "{x}\n{t}");
        assert_inert(&t, x);
        assert!(t.contains("rel=\"next\""), "{t}");
        // The file view: a multi-line hostile patch, then a withheld one.
        let mut fq = q.to_vec();
        fq.push(("path", x));
        let patch = format!("@@ -1 +1 @@\n-{x}\n+</pre>{x}\n");
        let mut one = results(vec![row(json!(patch), json!(null))], json!(null));
        one["change_count"] = json!(1);
        let (st, t) = render(&pairs(&fq), Outcome::Ok(&canned(x, one)), &a, Some((x, x)));
        assert_eq!(st, 200, "{x}\n{t}");
        assert_inert(&t, x);
        assert!(t.contains("\n+&lt;/pre&gt;"), "line breaks kept: {t}");
        assert!(
            t.contains("Patch shortened: 3 lines omitted, 2 lines cut at the line length budget."),
            "{t}"
        );
        assert!(t.contains("Incomplete"), "{t}");
        if x.contains('\u{202E}') {
            assert!(t.contains("<span class=\"ph\">U+202E</span>"), "{t}");
        }
        let mut withheld = results(vec![row(json!(null), json!(x))], json!(null));
        withheld["change_count"] = json!(1);
        let (st, t) = render(
            &pairs(&fq),
            Outcome::Ok(&canned(x, withheld)),
            &a,
            Some((x, x)),
        );
        assert_eq!(st, 200, "{x}\n{t}");
        assert_inert(&t, x);
        assert!(t.contains("Patch unavailable ("), "{t}");
        // An error, on a first page and a next page.
        let err = json!({"error": {"code": "unknown_ref", "detail": x, "hint": x, "reason": x}});
        let mut cq = q.to_vec();
        cq.push(("cursor", x));
        for rq in [&q[..], &cq[..]] {
            let (st, t) = render(&pairs(rq), Outcome::Err(404, &err), &a, Some((x, x)));
            assert_eq!(st, 404);
            assert_inert(&t, x);
        }
        // The form alone.
        let (_, t) = render(&pairs(&q), Outcome::Asked, &a, Some((x, x)));
        assert_inert(&t, x);
    }
}

/// A next page whose cursor no longer continues says so and offers the
/// first page; it does not tell the reader to reload the same link.
#[test]
fn an_expired_next_page_offers_the_first_page_not_a_reload() {
    let a = asset_paths();
    let err = json!({"error": {"code": "snapshot_expired", "hint": "retry without snapshot"}});
    let q = pairs(&[
        ("repo", "r"),
        ("base", "v1"),
        ("head", "main"),
        ("cursor", "lfc1.x"),
    ]);
    let (st, t) = render(&q, Outcome::Err(409, &err), &a, None);
    assert_eq!(st, 409);
    assert!(!t.contains("Reload it"), "{t}");
    assert!(t.contains("This next page cannot be shown"), "{t}");
    assert!(
        t.contains(
            "<a href=\"/compare?repo=r&amp;base=v1&amp;head=main\">Start comparison again</a>"
        ),
        "{t}"
    );
}

/// A tool error the page cannot read is the internal-error page, never a
/// page with no explanation.
#[test]
fn an_unreadable_error_is_the_internal_error_page() {
    let a = asset_paths();
    let q = pairs(&[("repo", "r"), ("base", "v1"), ("head", "main")]);
    let (st, t) = render(&q, Outcome::Err(500, &json!({"oops": true})), &a, None);
    assert_eq!(st, 500);
    assert!(t.contains("Internal error"), "{t}");
}

/// R89 (design decision on R20 L3): a file view whose answer is complete but
/// whose patch the tool shortened does not say "Complete": the panel says
/// the patch was shortened and names the file, as the note under the patch
/// does. Without a cut it still says "Complete".
#[test]
fn a_shortened_patch_is_not_complete_on_the_compare_page() {
    let a = asset_paths();
    let head = "2".repeat(40);
    let q = pairs(&[
        ("repo", "r"),
        ("base", "v1"),
        ("head", head.as_str()),
        ("path", "src/a.rs"),
    ]);
    let answer = |omitted: u64, shortened: u64| {
        let mut v = canned(
            "x",
            json!({
                "repo": "r",
                "base": {"commit": "1".repeat(40), "ref": "refs/tags/v1"},
                "head": {"commit": head},
                "changes": [{"path": "src/a.rs", "status": "M", "kind": "file",
                             "old_mode": "100644", "new_mode": "100644",
                             "old_blob": "3".repeat(40), "new_blob": "4".repeat(40),
                             "patch": "@@ -1 +1 @@\n-a\n+b\n", "reason": null,
                             "cut_lines": omitted, "cut_line_bytes": shortened}],
                "change_count": 1, "cursor": null,
            }),
        );
        v["complete"] = json!(true);
        v["truncation_reason"] = json!(null);
        v["skipped"] = json!([]);
        v["skipped_hint"] = json!(null);
        v
    };
    let (st, t) = render(&q, Outcome::Ok(&answer(7, 0)), &a, None);
    assert_eq!(st, 200, "{t}");
    assert!(!t.contains("<strong>Complete</strong>"), "{t}");
    assert!(
        t.contains("<strong>Incomplete: patch shortened</strong>"),
        "{t}"
    );
    assert!(
        t.contains("<li>src/a.rs: patch shortened (7 lines omitted)</li>"),
        "{t}"
    );
    assert!(t.contains("Patch shortened: 7 lines omitted."), "{t}");
    let (_, t) = render(&q, Outcome::Ok(&answer(0, 1)), &a, None);
    assert!(
        t.contains("<li>src/a.rs: patch shortened (1 line cut at the line length budget)</li>"),
        "{t}"
    );
    let (_, t) = render(&q, Outcome::Ok(&answer(0, 0)), &a, None);
    assert!(t.contains("<strong>Complete</strong>"), "{t}");
    assert!(!t.contains("shortened"), "{t}");
}

/// The page keys of the compare page's two views under the honesty rule:
/// the list of changed paths, and the file view (`path` set).
const LIST: &str = "/compare";
const FILE: &str = "/compare path";

/// The list request of the full answers: `v1` and `main` by name.
fn list_q() -> Vec<(String, String)> {
    pairs(&[("repo", "repoA"), ("base", "v1"), ("head", "main")])
}

/// The file request of the full answers.
fn file_q() -> Vec<(String, String)> {
    pairs(&[
        ("repo", "repoA"),
        ("base", "v1"),
        ("head", "main"),
        ("path", "pathA"),
    ])
}

/// A full envelope: every field the page reads, with a value.
fn full_env(results: Value) -> Value {
    json!({
        "complete": false,
        "truncation_reason": {"kind": "k_limit", "hint": "hintA"},
        "exact_topk": false,
        "order": "canonical",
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
        "results": results,
    })
}

fn full_sides() -> (Value, Value) {
    (
        json!({"commit": "1".repeat(40), "ref": "refs/tags/v1"}),
        json!({"commit": "2".repeat(40), "ref": "refs/heads/main"}),
    )
}

/// The full list answer: a later page with a cursor; a list carries no
/// patches.
fn full_list() -> Value {
    let (base, head) = full_sides();
    full_env(json!({
        "repo": "repoA", "base": base, "head": head, "change_count": 104, "cursor": "curA",
        "changes": [{"path": "pathA", "status": "M", "kind": "file",
                     "old_mode": "100644", "new_mode": "100755",
                     "old_blob": "3".repeat(40), "new_blob": "4".repeat(40)}],
    }))
}

/// The full file answer: one row with its (shortened) patch, or withheld
/// with a reason.
fn full_file(withheld: bool) -> Value {
    let (base, head) = full_sides();
    let mut row = json!({"path": "pathA", "status": "M", "kind": "file",
                         "old_mode": "100644", "new_mode": "100755",
                         "old_blob": "3".repeat(40), "new_blob": "4".repeat(40)});
    if withheld {
        row["reason"] = json!("budget");
    } else {
        row["patch"] = json!("@@ -1 +1 @@\n-a\n+b\n");
        row["cut_lines"] = json!(105);
        row["cut_line_bytes"] = json!(106);
        row["text_lossy"] = json!(true);
    }
    full_env(json!({
        "repo": "repoA", "base": base, "head": head, "change_count": 1, "changes": [row],
    }))
}

/// The unreadable-answer page: an unknown envelope key.
fn refusal(render: &dyn Fn(&Value) -> (u16, String), ok: &Value) -> (u16, String) {
    let mut v = ok.clone();
    v["new_envelope_field"] = json!(1);
    let r = render(&v);
    assert_eq!(r.0, 500, "{}", r.1);
    r
}

/// R89 (R20 review L4): the honesty rule on `/compare`. Every field either
/// view reads is shown, or listed in `NOT_SHOWN` with its reason; fields
/// tied to the request have one legal value (another is the
/// unreadable-answer page); a real answer's keys are all in the full
/// answers.
#[test]
fn compare_read_fields_are_shown_or_listed() {
    let a = asset_paths();
    let render_list = |v: &Value| render(&list_q(), Outcome::Ok(v), &a, None);
    let render_file = |v: &Value| render(&file_q(), Outcome::Ok(v), &a, None);
    let parity = |v: &mut Value| v["budget_profile"] = json!("parity");
    let added = |v: &mut Value| v["results"]["changes"][0]["status"] = json!("A");
    let symlink = |v: &mut Value| v["results"]["changes"][0]["kind"] = json!("symlink");
    let base = |v: &mut Value| v["results"]["base"]["commit"] = json!("7".repeat(40));
    let head = |v: &mut Value| v["results"]["head"]["commit"] = json!("8".repeat(40));
    let base_ref = |v: &mut Value| v["results"]["base"]["ref"] = json!("refs/heads/v1");
    let head_ref = |v: &mut Value| v["results"]["head"]["ref"] = json!("refs/remotes/o/main");
    let old_blob = |v: &mut Value| v["results"]["changes"][0]["old_blob"] = json!("5".repeat(40));
    let new_blob = |v: &mut Value| v["results"]["changes"][0]["new_blob"] = json!("6".repeat(40));
    let reason = |v: &mut Value| v["results"]["changes"][0]["reason"] = json!("binary");
    let changes: [web::Change<'_>; 10] = [
        ("budget_profile", &parity),
        ("results.changes[].status", &added),
        ("results.changes[].kind", &symlink),
        ("results.base.commit", &base),
        ("results.head.commit", &head),
        ("results.base.ref", &base_ref),
        ("results.head.ref", &head_ref),
        ("results.changes[].old_blob", &old_blob),
        ("results.changes[].new_blob", &new_blob),
        ("results.changes[].reason", &reason),
    ];
    let mut bad = Vec::new();
    let list = full_list();
    bad.extend(web::unshown_fields(
        LIST,
        &list,
        &changes,
        &["order", "results.repo"],
        &refusal(&render_list, &list),
        &render_list,
    ));
    for withheld in [false, true] {
        let file = full_file(withheld);
        for b in web::unshown_fields(
            FILE,
            &file,
            &changes,
            &[
                "order",
                "results.repo",
                "results.change_count",
                "results.changes[].path",
            ],
            &refusal(&render_file, &file),
            &render_file,
        ) {
            if !bad.contains(&b) {
                bad.push(b);
            }
        }
    }
    assert!(bad.is_empty(), "the honesty rule:\n{}", bad.join("\n"));

    // Every key of a real answer is in the full answers, at every level.
    let b = built(Hidden::Base, false);
    let core = history_core(&b.snap, false, true);
    let call = |args: Value| {
        lanternfish_server::tools::call_as(
            &core,
            &lanternfish_server::principal::Principal::user("bob"),
            "compare_revisions",
            &args,
            lanternfish_server::admission::CancelToken::new(),
            true,
        )
        .unwrap()
        .structured
    };
    let repo = history_web::REPO;
    let real = call(json!({"repo": repo, "base": "v1", "head": "main", "k": 2}));
    assert!(real["results"]["cursor"].is_string(), "{real}");
    web::keys_within(&real, &full_list(), "");
    let real = call(
        json!({"repo": repo, "base": "v1", "head": "main", "patch": true,
                           "path": "src/b.rs"}),
    );
    web::keys_within(&real, &full_file(false), "");
}

/// R89: the `REFUSED` fields of `/compare` make either view the
/// unreadable-answer page, byte for byte.
#[test]
fn compare_refused_fields_fail_closed() {
    use lanternfish_server::web::view::REFUSED;
    let a = asset_paths();
    type Render<'a> = Box<dyn Fn(&Value) -> (u16, String) + 'a>;
    let pages: [(&str, Value, Render<'_>); 2] = [
        (
            LIST,
            full_list(),
            Box::new(|v: &Value| render(&list_q(), Outcome::Ok(v), &a, None)),
        ),
        (
            FILE,
            full_file(false),
            Box::new(|v: &Value| render(&file_q(), Outcome::Ok(v), &a, None)),
        ),
    ];
    for (page, ok, render) in &pages {
        assert_eq!(render(ok).0, 200, "{page}");
        let unreadable = refusal(render.as_ref(), ok);
        let mut n = 0;
        for (_, f, _) in REFUSED.iter().filter(|(p, _, _)| p == page) {
            let mut v = ok.clone();
            let value = match *f {
                "rank" => json!({"profile": "strict", "version": "r2"}),
                "before" => json!(1),
                "history" => json!([{"repo": "r/a", "commits_walked": 1, "commits_in_scope": 2}]),
                "meta" => json!({"merges": "no diff"}),
                "skipped[].walked_until" => json!(1),
                _ => json!("lfc1.x"),
            };
            match f.split_once("[].") {
                Some((list, key)) => v[list][0][key] = value,
                None => v[*f] = value,
            }
            assert_eq!(render(&v), unreadable, "{page} {f}");
            n += 1;
        }
        assert!(n >= 6, "{page}: {n} refused");
    }
}

/// The JSON of a page's Tool call block, unescaped.
fn call_block_json(t: &str) -> Option<Value> {
    let i = t.find("<pre class=\"calljson\" id=\"call-json\">")?;
    let rest = &t[i + "<pre class=\"calljson\" id=\"call-json\">".len()..];
    serde_json::from_str(&web::unescape(&rest[..rest.find("</pre>")?])).ok()
}

/// R89 (U21): the compare page shows the call it sent, on an answer, an
/// error and an unreadable answer, with the cursor left out; the note
/// says only the web UI accepts `path`. The form alone has no block.
#[test]
fn the_compare_page_shows_the_call_it_sent() {
    let a = asset_paths();
    let mut q = file_q();
    q.push(("cursor".into(), "lfc1.x".into()));
    let want = json!({"name": "compare_revisions", "arguments":
        {"repo": "repoA", "base": "v1", "head": "main", "patch": true, "path": "pathA"}});
    let err = json!({"error": {"code": "unknown_ref", "detail": "d"}});
    let ok = full_file(false);
    let mut unreadable = ok.clone();
    unreadable["new_envelope_field"] = json!(1);
    for o in [
        Outcome::Ok(&ok),
        Outcome::Err(404, &err),
        Outcome::Ok(&unreadable),
    ] {
        let (_, t) = render(&q, o, &a, None);
        assert_eq!(t.matches("<details class=\"call\"").count(), 1, "{t}");
        assert_eq!(call_block_json(&t).as_ref(), Some(&want), "{t}");
        assert!(
            t.contains("Only the web UI accepts <code>path</code>"),
            "{t}"
        );
    }
    let (_, t) = render(&list_q(), Outcome::Ok(&full_list()), &a, None);
    let want = json!({"name": "compare_revisions", "arguments":
        {"repo": "repoA", "base": "v1", "head": "main", "patch": false}});
    assert_eq!(call_block_json(&t).as_ref(), Some(&want), "{t}");
    let (_, t) = render(&pairs(&[("repo", "repoA")]), Outcome::Asked, &a, None);
    assert!(!t.contains("<details class=\"call\""), "{t}");
}

/// R89 item 4 (design condition): for bob, every compare link the history
/// pages build (a blame commit against its `previous`, a commit page's
/// file against its first parent), and every commit page a history row
/// links to, is followed under every hidden variant. Each answers 200 and
/// is the same bytes as with nothing hidden: the links go through the
/// compare page's own checks and carry nothing hidden.
#[test]
fn history_compare_links_answer_alike_whatever_is_hidden() {
    use history_web::history_core_with;
    let pages_of = |v: Hidden| -> Vec<(String, u16, String)> {
        let b = built(v, matches!(v, Hidden::Added));
        let s = web::serve(
            history_core_with(&b.snap, true, true, Budgets::default()),
            web::tokens(),
            None,
            |_| {},
        );
        let c = s.sign_in(web::BOB);
        let get = |u: &str| {
            let r = s.get(u, Some(&c), &[]);
            (r.status, web::mask_csrf(&r.text()))
        };
        let start = [
            format!("/history?repo={REPO_Q}&path=src%2Fb.rs"),
            format!("/history?repo={REPO_Q}&path=src%2Fb.rs&lines=1-3"),
            format!("/blame?repo={REPO_Q}&path=src%2Fb.rs"),
            format!("/blame?repo={REPO_Q}&ref=v1&path=src%2Fa.rs"),
        ];
        let mut commit_pages = Vec::new();
        let mut compares = Vec::new();
        for u in &start {
            let (st, t) = get(u);
            assert_eq!(st, 200, "{v:?} {u}");
            for l in web::urls(&t) {
                if l.starts_with("/commit?") && !commit_pages.contains(&l) {
                    commit_pages.push(l);
                } else if l.starts_with("/compare?") && l.contains("&path=") {
                    compares.push(l);
                }
            }
        }
        assert!(commit_pages.len() >= 5, "{v:?}: {commit_pages:?}");
        let mut out = Vec::new();
        for u in &commit_pages {
            let (st, t) = get(u);
            assert_eq!(st, 200, "{v:?} {u}");
            compares.extend(
                web::urls(&t)
                    .into_iter()
                    .filter(|l| l.starts_with("/compare?") && l.contains("&path=")),
            );
            out.push((u.clone(), st, t));
        }
        compares.sort();
        compares.dedup();
        assert!(compares.len() >= 5, "{v:?}: {compares:?}");
        for u in &compares {
            let (st, t) = get(u);
            assert_eq!(st, 200, "{v:?} {u}\n{t}");
            assert!(t.contains("All changed files"), "{v:?} {u}");
            out.push((u.clone(), st, t));
        }
        out
    };
    let want = pages_of(Hidden::None);
    for v in [
        Hidden::Base,
        Hidden::Added,
        Hidden::HiddenHead,
        Hidden::Grafts,
        Hidden::Replace,
    ] {
        let got = pages_of(v);
        assert_eq!(
            got.iter().map(|x| &x.0).collect::<Vec<_>>(),
            want.iter().map(|x| &x.0).collect::<Vec<_>>(),
            "{v:?}: the same links"
        );
        for (g, w) in got.iter().zip(&want) {
            assert_eq!(g, w, "{v:?}: {}", g.0);
        }
    }
}
