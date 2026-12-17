//! Exit codes and the footer (design §6) for every completeness and
//! truncation combination, on scripted envelopes: the cases the fixture
//! stand cannot seed (§9.1 case 3: an incomplete answer without a hit),
//! paging, a mixed snapshot, `409` and `429`.

mod support;

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use support::*;

fn budget() -> Value {
    json!({"kind": "budget", "hint": "narrow"})
}

#[test]
fn complete_hit_and_miss() {
    let (r, b, _) = run_script(
        vec![ok(env(vec![row("a")], true, None, vec![], None))],
        false,
        &["hit"],
    );
    assert_eq!(r.code, 0);
    assert_eq!(r.out(), "h/r/a:x hit\n");
    assert!(
        r.err().starts_with("lfrg: complete · default branches"),
        "{}",
        r.err()
    );
    // The request: exhaustive, regex, spans.
    assert_eq!(b[0]["k"], Value::Null);
    assert_eq!(b[0]["regex"], json!(true));
    assert_eq!(b[0]["spans"], json!(true));
    let (r, _, _) = run_script(
        vec![ok(env(vec![], true, None, vec![], None))],
        false,
        &["hit"],
    );
    assert_eq!(r.code, 1);
    assert!(r.out.is_empty());
}

#[test]
fn incomplete_exits_3_with_or_without_a_hit() {
    for rows in [vec![row("a")], vec![]] {
        let (r, _, _) = run_script(
            vec![ok(env(rows.clone(), false, Some(budget()), vec![], None))],
            false,
            &["hit"],
        );
        assert_eq!(r.code, 3, "{rows:?}");
        assert!(
            r.err().contains("INCOMPLETE (exit 3): budget cut"),
            "{}",
            r.err()
        );
        // --no-footer cannot hide it.
        let (r, _, _) = run_script(
            vec![ok(env(rows, false, Some(budget()), vec![], None))],
            false,
            &["--no-footer", "hit"],
        );
        assert_eq!(r.code, 3);
        assert!(r.err().contains("INCOMPLETE"));
    }
    // A view shortfall: complete false with a skip and no truncation.
    let held =
        json!({"reason": "repo_held", "scope": {"repo": "h/r"}, "suggested": {"hint": "wait"}});
    let (r, _, _) = run_script(
        vec![ok(env(vec![], false, None, vec![held.clone()], None))],
        false,
        &["--why", "hit"],
    );
    assert_eq!(r.code, 3);
    assert!(r.err().contains("1 repo_held"), "{}", r.err());
    assert!(
        r.err().contains("skipped: repo_held h/r: wait"),
        "{}",
        r.err()
    );
}

#[test]
fn pages_with_a_cursor_are_not_a_shortfall() {
    let k = json!({"kind": "k_limit"});
    let (r, b, _) = run_script(
        vec![
            ok(env(
                vec![row("a")],
                false,
                Some(k.clone()),
                vec![],
                Some("c1"),
            )),
            ok(env(
                vec![row("b")],
                false,
                Some(json!({"kind": "cap"})),
                vec![],
                Some("c2"),
            )),
            ok(env(vec![row("c")], true, None, vec![], None)),
        ],
        false,
        &["hit"],
    );
    assert_eq!(r.code, 0, "{}", r.err());
    assert_eq!(r.out(), "h/r/a:x hit\nh/r/b:x hit\nh/r/c:x hit\n");
    assert_eq!(b[1]["cursor"], json!("c1"));
    assert_eq!(b[2]["cursor"], json!("c2"));
    // A cursor page that also carries a skip is a shortfall.
    let held = json!({"reason": "ref_stale", "scope": {"repo": "h/r", "ref": "refs/heads/main"}});
    let (r, _, _) = run_script(
        vec![
            ok(env(
                vec![row("a")],
                false,
                Some(k.clone()),
                vec![held],
                Some("c1"),
            )),
            ok(env(vec![], true, None, vec![], None)),
        ],
        false,
        &["hit"],
    );
    assert_eq!(r.code, 3, "{}", r.err());
    // So is one with `also`.
    let (r, _, _) = run_script(
        vec![
            ok(env(
                vec![row("a")],
                false,
                Some(json!({"kind": "k_limit", "also": ["budget"]})),
                vec![],
                Some("c1"),
            )),
            ok(env(vec![], true, None, vec![], None)),
        ],
        false,
        &["hit"],
    );
    assert_eq!(r.code, 3, "{}", r.err());
    assert!(r.err().contains("row limit+budget"), "{}", r.err());
}

#[test]
fn quiet_follows_ruling_1() {
    let k = json!({"kind": "k_limit"});
    // Own k:1 with a hit: certain.
    let (r, b, _) = run_script(
        vec![ok(env(
            vec![row("a")],
            false,
            Some(k.clone()),
            vec![],
            Some("c"),
        ))],
        false,
        &["-q", "hit"],
    );
    assert_eq!(r.code, 0, "{}", r.err());
    assert!(r.out.is_empty() && r.err.is_empty(), "{}", r.err());
    assert_eq!(b[0]["k"], json!(1));
    assert_eq!(b.len(), 1, "-q stops at the first hit");
    // k_limit plus a skip: 3.
    let sk = json!({"reason": "repo_held", "scope": {"repo": "h/q"}});
    let (r, _, _) = run_script(
        vec![ok(env(
            vec![row("a")],
            false,
            Some(k.clone()),
            vec![sk],
            Some("c"),
        ))],
        false,
        &["-q", "hit"],
    );
    assert_eq!(r.code, 3);
    // A hit under a budget cut: 3.
    let (r, _, _) = run_script(
        vec![ok(env(vec![row("a")], false, Some(budget()), vec![], None))],
        false,
        &["-q", "hit"],
    );
    assert_eq!(r.code, 3);
    // No hit: 1 if complete, else 3.
    let (r, _, _) = run_script(
        vec![ok(env(vec![], true, None, vec![], None))],
        false,
        &["-q", "hit"],
    );
    assert_eq!(r.code, 1);
    let (r, _, _) = run_script(
        vec![ok(env(vec![], false, Some(budget()), vec![], None))],
        false,
        &["-q", "hit"],
    );
    assert_eq!(r.code, 3);
}

#[test]
fn quiet_with_a_client_filter_pages_until_a_kept_row() {
    let k = json!({"kind": "k_limit"});
    let (r, b, _) = run_script(
        vec![
            ok(env(
                vec![row("vendor/a.go")],
                false,
                Some(k.clone()),
                vec![],
                Some("c1"),
            )),
            ok(env(
                vec![row("src/b.go")],
                false,
                Some(k.clone()),
                vec![],
                Some("c2"),
            )),
        ],
        false,
        &["-q", "-g", "!vendor", "hit"],
    );
    assert_eq!(r.code, 0, "{}", r.err());
    assert_eq!(b.len(), 2);
    assert_eq!(b[0]["k"], json!(100));
}

#[test]
fn unknown_ref_exits_2_even_though_complete() {
    let sk = json!({"reason": "unknown_ref", "scope": {"ref": "nope"}, "suggested": {"hint": "no visible ref matches"}});
    let (r, _, _) = run_script(
        vec![ok(env(vec![], true, None, vec![sk], None))],
        false,
        &["--refs", "nope", "hit"],
    );
    assert_eq!(r.code, 2);
    assert!(
        r.err().contains("nothing visible matches `nope`"),
        "{}",
        r.err()
    );
    assert!(!r.err().contains("complete ·"), "{}", r.err());
}

#[test]
fn two_index_states_are_an_error() {
    let k = json!({"kind": "k_limit"});
    let mut p2 = env(vec![row("b")], true, None, vec![], None);
    p2["generation"] = json!("v1:other");
    let (r, _, _) = run_script(
        vec![
            ok(env(vec![row("a")], false, Some(k), vec![], Some("c1"))),
            ok(p2),
        ],
        false,
        &["hit"],
    );
    assert_eq!(r.code, 2);
    assert!(r.err().contains("two index states"), "{}", r.err());
}

#[test]
fn snapshot_expiry_restarts_once_on_a_terminal_and_fails_on_a_pipe() {
    let k = json!({"kind": "k_limit"});
    let expired = status(409, json!({"error": {"code": "snapshot_expired"}}), vec![]);
    let first = || {
        ok(env(
            vec![row("a")],
            false,
            Some(k.clone()),
            vec![],
            Some("c1"),
        ))
    };
    // Terminal: buffered, so it starts over once and prints one clean answer.
    let (r, b, _) = run_script(
        vec![
            first(),
            expired.clone(),
            first(),
            ok(env(vec![row("b")], true, None, vec![], None)),
        ],
        true,
        &["--color", "never", "hit"],
    );
    assert_eq!(r.code, 0, "{}", r.err());
    assert_eq!(b.len(), 4);
    assert_eq!(r.out().matches("h/r/a").count(), 1, "{}", r.out());
    // A second expiry: exit 2.
    let (r, _, _) = run_script(
        vec![first(), expired.clone(), first(), expired.clone()],
        true,
        &["hit"],
    );
    assert_eq!(r.code, 2);
    // Pipe: output already streamed cannot be withdrawn: exit 2.
    let (r, _, _) = run_script(vec![first(), expired], false, &["hit"]);
    assert_eq!(r.code, 2);
    assert!(r.err().contains("snapshot_expired"), "{}", r.err());
}

#[test]
fn overload_is_retried_three_times_then_fails() {
    let busy = || {
        status(
            429,
            json!({"error": {"code": "overloaded"}}),
            vec![("retry-after", "2")],
        )
    };
    let (r, _, sleeps) = run_script(
        vec![
            busy(),
            busy(),
            ok(env(vec![row("a")], true, None, vec![], None)),
        ],
        false,
        &["hit"],
    );
    assert_eq!(r.code, 0);
    assert_eq!(sleeps, vec![std::time::Duration::from_secs(2); 2]);
    let (r, _, sleeps) = run_script(vec![busy(), busy(), busy(), busy()], false, &["hit"]);
    assert_eq!(r.code, 2);
    assert_eq!(sleeps.len(), 3);
    assert!(r.err().contains("overloaded"), "{}", r.err());
}

#[test]
fn tool_errors_print_code_detail_hint_escaped() {
    let e = status(
        400,
        json!({"error": {"code": "invalid_query", "detail": "bad \u{1b}[31m", "hint": "fix\u{202e}"}}),
        vec![],
    );
    let (r, _, _) = run_script(vec![e], false, &["hit"]);
    assert_eq!(r.code, 2);
    assert_eq!(
        r.err(),
        "lfrg: invalid_query: bad \\x1b[31m (fix\\u{202e})\n"
    );
}

#[test]
fn a_401_without_a_saved_login_is_one_request_and_exit_2() {
    let (r, b, _) = run_script(vec![status(401, json!({}), vec![])], false, &["hit"]);
    assert_eq!(r.code, 2);
    assert_eq!(b.len(), 1);
    assert!(r.err().contains("lfrg login"), "{}", r.err());
    assert!(
        !r.err().contains("SECRET-TOKEN-VALUE"),
        "the token must not be printed: {}",
        r.err()
    );
}

#[test]
fn repo_counts_mark_lower_bounds() {
    let rows = vec![
        json!({"repo": "h/r", "ref": "refs/heads/main", "indexed_commit": "c", "match_count": 4, "file_count": 2, "exact": true}),
        json!({"repo": "h/s", "ref": "refs/heads/main", "indexed_commit": "c", "match_count": 9, "file_count": 1, "exact": false}),
    ];
    let (r, b, _) = run_script(
        vec![ok(env(rows, false, Some(budget()), vec![], None))],
        false,
        &["--count-by-repo", "hit"],
    );
    assert_eq!(r.code, 3);
    assert_eq!(r.out(), "h/r@refs/heads/main:4\nh/s@refs/heads/main:~9\n");
    assert_eq!(b[0]["mode"], json!("repo_counts"));
    assert!(b[0].get("order").is_none() && b[0].get("k").is_none());
}

/// `lfrg X | head`: once the reader is gone, no further page is fetched
/// and nothing more is printed. A hit was printed, so the exit is 0 when
/// nothing else fell short; a shortfall already seen still exits 3.
#[test]
fn a_closed_pipe_stops_paging() {
    let k_limit = || Some(json!({"kind": "k_limit", "hint": "next page"}));
    for (skips, code) in [
        (vec![], 0),
        (
            vec![json!({"reason": "timeout", "scope": {"repo": "h/q"}})],
            3,
        ),
    ] {
        let s = Arc::new(Script {
            replies: Mutex::new(vec![
                ok(env(
                    vec![row("a"), row("b")],
                    false,
                    k_limit(),
                    skips,
                    Some("c1"),
                )),
                ok(env(vec![row("c")], true, None, vec![], None)),
            ]),
            bodies: Mutex::new(vec![]),
        });
        let mut sys = Mem {
            fake: Some(s.clone()),
            pipe: Some(Pipe {
                cap: 4,
                buf: vec![],
            }),
            ..Mem::default()
        };
        sys.env
            .insert("LANTERNFISH_SERVER".into(), "https://s.example.test".into());
        sys.env
            .insert("LANTERNFISH_TOKEN".into(), "SECRET-TOKEN-VALUE".into());
        let r = lfrg_with(&mut sys, &["hit"]);
        assert_eq!(
            s.bodies.lock().unwrap().len(),
            1,
            "a page was fetched after the reader left"
        );
        assert_eq!(r.out(), "h/r/");
        assert_eq!(r.code, code, "{}", r.err());
        assert!(!r.err().contains("complete"), "{}", r.err());
    }
}

fn skip(reason: &str) -> Value {
    json!({"reason": reason, "scope": {"repo": "h/r", "ref": "refs/heads/main"},
           "suggested": {"param": "scope", "hint": "h"}})
}

fn k_limit() -> Option<Value> {
    Some(json!({"kind": "k_limit", "hint": "next page"}))
}

/// Review M1 (design decision): informational skips (path-only, repo
/// unavailable, no visible default) on a complete answer go in the footer
/// and do not force exit 3, on one page or across pages, deduplicated.
#[test]
fn informational_skips_do_not_make_an_answer_incomplete() {
    // One page.
    let (r, _, _) = run_script(
        vec![ok(env(
            vec![row("a")],
            true,
            None,
            vec![skip("binary")],
            None,
        ))],
        false,
        &["hit"],
    );
    assert_eq!(r.code, 0, "{}", r.err());
    assert!(
        r.err().contains("complete · default branches"),
        "{}",
        r.err()
    );
    assert!(r.err().contains("not searched: 1 binary"), "{}", r.err());
    // Two pages carrying the same entry: one entry, exit 0.
    let (r, _, _) = run_script(
        vec![
            ok(env(
                vec![row("a")],
                false,
                k_limit(),
                vec![skip("binary")],
                Some("c1"),
            )),
            ok(env(vec![row("b")], true, None, vec![skip("binary")], None)),
        ],
        false,
        &["hit"],
    );
    assert_eq!(r.code, 0, "{}", r.err());
    assert!(r.err().contains("not searched: 1 binary ("), "{}", r.err());
    // -q, with the same skip.
    let (r, _, _) = run_script(
        vec![ok(env(
            vec![row("a")],
            false,
            k_limit(),
            vec![skip("binary")],
            Some("c1"),
        ))],
        false,
        &["-q", "hit"],
    );
    assert_eq!(r.code, 0, "{}", r.err());
    for reason in [
        "file_too_large",
        "repo_unavailable",
        "no_visible_default",
        "symlink",
    ] {
        let (r, _, _) = run_script(
            vec![ok(env(vec![], true, None, vec![skip(reason)], None))],
            false,
            &["hit"],
        );
        assert_eq!(r.code, 1, "{reason}: {}", r.err());
    }
    // An overflow next to path-only entries hides only such entries.
    let (r, _, _) = run_script(
        vec![ok(env(
            vec![row("a")],
            true,
            None,
            vec![skip("binary"), skip("overflow")],
            None,
        ))],
        false,
        &["hit"],
    );
    assert_eq!(r.code, 0, "{}", r.err());
}

/// ...and anything the client does not recognise fails closed.
#[test]
fn unrecognised_skips_and_bare_overflow_exit_3() {
    for skips in [
        vec![skip("brand_new_reason")],
        vec![skip("overflow")],
        vec![json!({"scope": {}})],
    ] {
        let (r, _, _) = run_script(
            vec![ok(env(vec![row("a")], true, None, skips.clone(), None))],
            false,
            &["hit"],
        );
        assert_eq!(r.code, 3, "{skips:?}: {}", r.err());
        assert!(r.err().contains("INCOMPLETE (exit 3)"), "{}", r.err());
        let (r, _, _) = run_script(
            vec![ok(env(
                vec![row("a")],
                false,
                k_limit(),
                skips.clone(),
                Some("c1"),
            ))],
            false,
            &["-q", "hit"],
        );
        assert_eq!(r.code, 3, "-q {skips:?}");
    }
}

/// -q against a backend with no cursor (k_limit, no cursor): a found hit
/// is the client's own stop (ruling 1); with no kept row it is not.
#[test]
fn quiet_k_limit_without_a_cursor() {
    let (r, _, _) = run_script(
        vec![ok(env(vec![row("a")], false, k_limit(), vec![], None))],
        false,
        &["-q", "hit"],
    );
    assert_eq!(r.code, 0, "{}", r.err());
    // -g drops the only row: nothing found, nothing more to fetch.
    let (r, _, _) = run_script(
        vec![ok(env(vec![row("a.txt")], false, k_limit(), vec![], None))],
        false,
        &["-q", "-g", "*.rs", "-g", "!x", "hit"],
    );
    assert_eq!(r.code, 3, "{}", r.err());
}

/// The reviewer's probe on the real server: a binary file under the
/// searched directory made `-q Needle src` exit 3.
#[test]
fn a_binary_file_in_scope_on_the_real_server() {
    let dir = tmp();
    let files: Files = vec![
        ("src/a.go", b"Needle a\n".to_vec()),
        ("src/b.go", b"Needle b\n".to_vec()),
        ("src/blob.bin", b"Needle\0\x01\x02binary\n".to_vec()),
    ];
    let m = make_corpus(dir.path(), &[("h/acme/bin", "main", vec![("main", files)])]);
    let snap = build_index(&m, &dir.path().join("idx"));
    let vis = visibility(json!({"principals": {"alice": ["h/acme/*"]}}));
    let url = serve(core(&snap, vis), Default::default());
    for args in [
        &["-q", "Needle", "src"][..],
        &["-q", "Needle"],
        &["-l", "Needle", "src"],
        &["-q", "-t", "go", "Needle"],
    ] {
        let r = lfrg(&url, ALICE, false, args);
        assert_eq!(r.code, 0, "{args:?}: {}", r.err());
    }
    let r = lfrg(&url, ALICE, false, &["-l", "Needle", "src"]);
    assert_eq!(r.out(), "h/acme/bin/src/a.go\nh/acme/bin/src/b.go\n");
    assert!(r.err().contains("not searched: 1 binary"), "{}", r.err());
    till_exit(dir);
}

/// The client's informational reasons follow the server's: every
/// path-only and informational reason, and nothing that the server counts
/// as a view shortfall.
#[test]
fn informational_reasons_follow_the_server() {
    use lanternfish_client::INFORMATIONAL;
    use lanternfish_server::meta;
    for r in meta::PATH_ONLY_REASONS {
        assert!(INFORMATIONAL.contains(&r), "{r}");
    }
    // The overflow waiver uses exactly the classes the server keeps last
    // when it cuts the list (meta::finish_skipped): path-only and
    // informational. no_visible_default is kept with the shortfalls, so it
    // must not waive an overflow (re-read HIGH R1).
    use lanternfish_client::KEPT_LAST;
    for r in KEPT_LAST {
        assert!(meta::is_kept_last(r), "{r}");
    }
    // R121: refs_unnameable is kept with the shortfalls (it can be the
    // reason an absence answer is short), and is informational only on an
    // answer that found rows, on both sides.
    use lanternfish_client::ABSENCE_SHORTFALL;
    assert_eq!(ABSENCE_SHORTFALL, meta::ABSENCE_SHORTFALL_REASONS);
    for r in ABSENCE_SHORTFALL {
        assert!(meta::is_informational(r), "{r}");
        assert!(!meta::is_kept_last(r), "{r}");
        assert!(
            !KEPT_LAST.contains(&r) && !INFORMATIONAL.contains(&r),
            "{r}"
        );
    }
    for r in meta::PATH_ONLY_REASONS
        .into_iter()
        .chain(["repo_unavailable"])
    {
        assert!(KEPT_LAST.contains(&r), "{r}");
    }
    // For the exit code, INFORMATIONAL is that set plus no_visible_default
    // (design decision).
    for r in INFORMATIONAL {
        assert!(KEPT_LAST.contains(&r) || r == "no_visible_default", "{r}");
    }
    assert_eq!(INFORMATIONAL.len(), KEPT_LAST.len() + 1);
}

/// Review LOW 1: spans that are reversed, past the line or inside a
/// character exit 2 in every output form, never a panic.
#[test]
fn malformed_spans_exit_2() {
    let bad = |text: &str, spans: Value| {
        json!({"repo": "h/r", "ref": "refs/heads/main", "path": "a", "indexed_commit": "c",
               "match_count": 1, "lines": [[1, text]], "spans": [spans]})
    };
    for row in [
        bad("é hit", json!([[1, 3]])),
        bad("x hit", json!([[4, 2]])),
        bad("x hit", json!([[2, 99]])),
        bad("x hit", json!([["2", 3]])),
        bad("x hit", json!([[2]])),
    ] {
        for args in [
            &["-o", "hit"][..],
            &["--json", "hit"],
            &["--vimgrep", "hit"],
            &["-w", "-o", "hit"],
            &["hit"],
        ] {
            let (r, _, _) = run_script(
                vec![ok(env(vec![row.clone()], true, None, vec![], None))],
                false,
                args,
            );
            assert_eq!(r.code, 2, "{args:?} {row}: {}", r.err());
            assert!(r.err().contains("malformed spans"), "{}", r.err());
        }
    }
}

/// Review LOW 5 and LOW 7: server text on stderr (error details, the
/// unknown_ref hint, --why lines with repository-controlled ref names) is
/// escaped; on a terminal stderr the escapes are in reverse video, as on
/// stdout (§7).
#[test]
fn server_text_on_stderr_is_escaped() {
    let hostile = "ref\u{1b}[2J\u{202e}x";
    let unknown = json!({"reason": "unknown_ref", "scope": {"repo": "h/r", "ref": hostile},
                         "suggested": {"param": "refs", "hint": format!("visible refs: {hostile}")}});
    let timeout = json!({"reason": "sync_error", "scope": {"repo": "h/r", "ref": hostile},
                         "suggested": {"param": "refs", "hint": hostile}});
    let error = status(
        400,
        json!({"error": {"code": "bad", "detail": hostile, "hint": hostile}}),
        vec![],
    );
    let pages = || {
        vec![
            vec![ok(env(vec![], true, None, vec![unknown.clone()], None))],
            vec![ok(env(
                vec![row("a")],
                false,
                None,
                vec![timeout.clone()],
                None,
            ))],
            vec![error.clone()],
        ]
    };
    for (replies, args) in
        pages()
            .into_iter()
            .zip([&["--refs", "x", "hit"][..], &["--why", "hit"], &["hit"]])
    {
        let (r, _, _) = run_script_err(replies, false, false, args);
        assert!(!r.err.contains(&0x1b), "{args:?}: {:?}", r.err());
        assert!(!r.err().contains('\u{202e}'), "{args:?}");
        assert!(
            r.err().contains("ref\\x1b[2J\\u{202e}x"),
            "{args:?}: {}",
            r.err()
        );
    }
    for (replies, args) in
        pages()
            .into_iter()
            .zip([&["--refs", "x", "hit"][..], &["--why", "hit"], &["hit"]])
    {
        let (r, _, _) = run_script_err(replies, false, true, args);
        assert!(
            r.err()
                .contains("ref\x1b[7m\\x1b\x1b[27m[2J\x1b[7m\\u{202e}\x1b[27mx"),
            "{args:?}: {:?}",
            r.err()
        );
    }
}

/// Review LOW 9: a run that exits 2 on an unknown ref does not say
/// `complete: true` in its --json summary.
#[test]
fn json_summary_is_not_complete_on_exit_2() {
    let unknown = json!({"reason": "unknown_ref", "scope": {"repo": "h/r", "ref": "nope"},
                         "suggested": {"param": "refs", "hint": "visible refs: main"}});
    let (r, _, _) = run_script(
        vec![ok(env(vec![row("a")], true, None, vec![unknown], None))],
        false,
        &["--json", "--refs", "nope", "hit"],
    );
    assert_eq!(r.code, 2);
    let summary: Value = serde_json::from_str(r.out().lines().last().unwrap()).unwrap();
    assert_eq!(summary["type"], "summary");
    assert_eq!(
        summary["data"]["lanternfish"]["complete"], false,
        "{summary}"
    );
    // A complete answer still says true.
    let (r, _, _) = run_script(
        vec![ok(env(
            vec![row("a")],
            true,
            None,
            vec![skip("binary")],
            None,
        ))],
        false,
        &["--json", "hit"],
    );
    assert_eq!(r.code, 0);
    let summary: Value = serde_json::from_str(r.out().lines().last().unwrap()).unwrap();
    assert_eq!(
        summary["data"]["lanternfish"]["complete"], true,
        "{summary}"
    );
}

fn no_default(repo: &str) -> Value {
    json!({"reason": "no_visible_default", "scope": {"repo": repo},
           "suggested": {"param": "refs", "hint": "visible refs: refs/heads/dev"}})
}

/// The design decision on no_visible_default: when it leaves the whole
/// requested scope unsearched, exit 2 (like OQ8): "nothing searched" never
/// passes an absence check as 1. When other repositories in scope were
/// searched, it is informational (footer).
#[test]
fn no_visible_default_on_the_whole_scope_exits_2() {
    for args in [
        &["--repo", "h/x", "hit"][..],
        &["-q", "--repo", "h/x", "hit"],
        &["-l", "--repo", "h/x", "--repo", "h/x", "hit"],
    ] {
        let (r, _, _) = run_script(
            vec![ok(env(vec![], true, None, vec![no_default("h/x")], None))],
            false,
            args,
        );
        assert_eq!(r.code, 2, "{args:?}: {}", r.err());
        assert!(
            r.err().contains(
                "nothing searched: h/x has no visible default branch (visible refs: refs/heads/dev)"
            ),
            "{}",
            r.err()
        );
    }
    let (r, _, _) = run_script(
        vec![ok(env(vec![], true, None, vec![no_default("h/x")], None))],
        false,
        &["--json", "--repo", "h/x", "hit"],
    );
    assert_eq!(r.code, 2);
    let summary: Value = serde_json::from_str(r.out().lines().last().unwrap()).unwrap();
    assert_eq!(
        summary["data"]["lanternfish"]["complete"], false,
        "{summary}"
    );
}

#[test]
fn no_visible_default_beside_searched_repositories_is_informational() {
    // R113 (audit M2, design decision): with --repo, a named repository
    // left unsearched is a shortfall (exit 3); tests/audit_r113.rs.
    for args in [&["hit"][..], &["-q", "hit"]] {
        let (r, _, _) = run_script(
            vec![ok(env(vec![], true, None, vec![no_default("h/x")], None))],
            false,
            args,
        );
        assert_eq!(r.code, 1, "{args:?}: {}", r.err());
        if !args.contains(&"-q") {
            assert!(
                r.err().contains("not searched: 1 no_visible_default"),
                "{}",
                r.err()
            );
        }
    }
}

/// Re-read HIGH R1: the server keeps no_visible_default with the
/// shortfalls when it cuts skipped[] to 49 plus an overflow, so an
/// overflow beside only no_visible_default entries may hide a shortfall.
#[test]
fn an_overflow_beside_no_visible_default_counts() {
    let mut skips: Vec<Value> = (0..49).map(|i| no_default(&format!("h/r{i:02}"))).collect();
    skips.push(skip("overflow"));
    let (r, _, _) = run_script(
        vec![ok(env(vec![], true, None, skips.clone(), None))],
        false,
        &["hit"],
    );
    assert_eq!(r.code, 3, "{}", r.err());
    let (r, _, _) = run_script(
        vec![ok(env(
            vec![row("a")],
            false,
            k_limit(),
            skips.clone(),
            Some("c1"),
        ))],
        false,
        &["-q", "hit"],
    );
    assert_eq!(r.code, 3, "{}", r.err());
    // Control: path-only entries are kept last, so their overflow hides
    // only more of them.
    let mut skips: Vec<Value> = (0..49).map(|_| skip("binary")).collect();
    skips.push(skip("overflow"));
    let (r, _, _) = run_script(
        vec![ok(env(vec![row("a")], false, k_limit(), skips, Some("c1")))],
        false,
        &["-q", "hit"],
    );
    assert_eq!(r.code, 0, "{}", r.err());
}

/// Re-read R2: two spellings of one repository (a full id and its
/// owner/name shorthand) still leave nothing searched.
#[test]
fn nothing_searched_counts_repositories_not_spellings() {
    let (r, _, _) = run_script(
        vec![ok(env(
            vec![],
            true,
            None,
            vec![no_default("h/acme/x")],
            None,
        ))],
        false,
        &["--repo", "acme/x", "--repo", "h/acme/x", "hit"],
    );
    assert_eq!(r.code, 2, "{}", r.err());
    // A second, different repository was searched: the named one was not,
    // so the run is incomplete (R113, audit M2, design decision).
    let (r, _, _) = run_script(
        vec![ok(env(
            vec![],
            true,
            None,
            vec![no_default("h/acme/x")],
            None,
        ))],
        false,
        &["--repo", "acme/x", "--repo", "h/acme/y", "hit"],
    );
    assert_eq!(r.code, 3, "{}", r.err());
    assert!(r.err().contains("`acme/x` resolved to"), "{}", r.err());
}

/// Re-read R3: a closed pipe after a complete:true page with a cursor and
/// an unrecognised skip exits 3, not 0.
#[test]
fn a_closed_pipe_after_an_unrecognised_skip_exits_3() {
    let s = Arc::new(Script {
        replies: Mutex::new(vec![
            ok(env(
                vec![row("a"), row("b")],
                true,
                None,
                vec![skip("brand_new_reason")],
                Some("c1"),
            )),
            ok(env(vec![row("c")], true, None, vec![], None)),
        ]),
        bodies: Mutex::new(vec![]),
    });
    let mut sys = Mem {
        fake: Some(s.clone()),
        pipe: Some(Pipe {
            cap: 4,
            buf: vec![],
        }),
        ..Mem::default()
    };
    sys.env
        .insert("LANTERNFISH_SERVER".into(), "https://s.example.test".into());
    sys.env
        .insert("LANTERNFISH_TOKEN".into(), "SECRET-TOKEN-VALUE".into());
    let r = lfrg_with(&mut sys, &["hit"]);
    assert_eq!(s.bodies.lock().unwrap().len(), 1);
    assert_eq!(r.code, 3, "{}", r.err());
}

/// R92 (review LOW 2): a server whose `[serve.tools] on_incomplete` is
/// `"error"` refuses a partial answer with a 422 `incomplete`. lfrg says
/// what was short (the error's own `skipped[]`) and exits 3, never 2, and
/// its hint names nothing lfrg cannot do (it has no `on_incomplete`).
#[test]
fn an_incomplete_refusal_exits_3() {
    let held = json!({"reason": "repo_held", "scope": {"repo": "h/r"}, "suggested": {"param": "scope", "hint": "wait"}});
    let e = status(
        422,
        json!({"error": {
            "code": "incomplete",
            "detail": "incomplete: repo_held; on_incomplete is \"error\", so no partial answer is returned (see skipped)",
            "hint": "narrow the scope to what is searchable now, retry later, or pass on_incomplete: \"disclose\" for the partial answer",
            "complete": false,
            "truncation": null,
            "skipped": [held],
        }}),
        vec![],
    );
    let (r, _, _) = run_script(vec![e.clone()], false, &["hit"]);
    assert_eq!(r.code, 3, "{}", r.err());
    let err = r.err();
    assert!(r.out.is_empty());
    assert!(err.contains("INCOMPLETE (exit 3)"), "{err}");
    assert!(err.contains("1 repo_held"), "{err}");
    assert!(err.contains("[serve.tools]"), "{err}");
    assert!(!err.contains("on_incomplete: \"disclose\""), "{err}");
    // --why lists the entries.
    let (r, _, _) = run_script(vec![e], false, &["--why", "hit"]);
    assert_eq!(r.code, 3);
    assert!(
        r.err().contains("skipped: repo_held h/r: wait"),
        "{}",
        r.err()
    );
    // Another 422 code stays an error (2).
    let other = status(
        422,
        json!({"error": {"code": "invalid_query", "detail": "x"}}),
        vec![],
    );
    let (r, _, _) = run_script(vec![other], false, &["hit"]);
    assert_eq!(r.code, 2);
}

/// R121 (design decision on R117 review M1): `refs_unnameable` on an
/// answer that found nothing is a shortfall, whatever `complete` says
/// (R121 servers say `false`; an older one said `true`): exit 3, never a
/// clean "not found". On an answer with rows it stays informational: the
/// footer lists it and the exit is 0.
#[test]
fn unnameable_refs_on_an_absence_answer_exit_3() {
    let un = json!({"reason": "refs_unnameable", "scope": {"repo": "h/r"}, "count": 3,
                    "suggested": {"param": "refs", "hint": "h"}});
    for complete in [false, true] {
        for args in [&["hit"][..], &["-q", "hit"], &["--no-footer", "hit"]] {
            let (r, _, _) = run_script(
                vec![ok(env(vec![], complete, None, vec![un.clone()], None))],
                false,
                args,
            );
            assert_eq!(r.code, 3, "complete {complete} {args:?}: {}", r.err());
            if args.len() == 1 {
                assert!(
                    r.err().contains("INCOMPLETE (exit 3): 1 refs_unnameable"),
                    "{}",
                    r.err()
                );
            }
        }
    }
    let (r, _, _) = run_script(
        vec![ok(env(vec![row("a")], true, None, vec![un.clone()], None))],
        false,
        &["hit"],
    );
    assert_eq!(r.code, 0, "{}", r.err());
    assert!(
        r.err().contains("not searched: 1 refs_unnameable"),
        "{}",
        r.err()
    );
    // A later page with no rows of an answer whose earlier pages had some
    // (`before`) is not an absence.
    let mut last = env(vec![], true, None, vec![un.clone()], None);
    last["before"] = json!(1);
    let (r, _, _) = run_script(
        vec![
            ok(env(
                vec![row("a")],
                false,
                k_limit(),
                vec![un.clone()],
                Some("c1"),
            )),
            ok(last),
        ],
        false,
        &["hit"],
    );
    assert_eq!(r.code, 0, "{}", r.err());
}

/// R121 review HIGH 3: absence is decided once for the run, on the rows
/// the client kept after its own filters. A negated glob (client-side
/// only) that drops every server row leaves nothing found, so a
/// `refs_unnameable` entry makes the run incomplete: exit 3, never 1,
/// whatever the server said of a page that had rows. The same under -q,
/// whose later page (`before` 1) found nothing.
#[test]
fn a_client_filter_that_drops_every_row_over_unnameable_refs_exits_3() {
    let un = json!({"reason": "refs_unnameable", "scope": {"repo": "h/r"}, "count": 1,
                    "suggested": {"param": "refs", "hint": "h"}});
    let mut wrong = Vec::new();
    for complete in [true, false] {
        let (r, _, _) = run_script(
            vec![ok(env(
                vec![row("a.md")],
                complete,
                None,
                vec![un.clone()],
                None,
            ))],
            false,
            &["--all-refs", "-g", "!*.md", "hit"],
        );
        if r.code != 3 {
            wrong.push(format!("complete {complete}: exit {}: {}", r.code, r.err()));
        } else {
            assert!(
                r.err().contains("INCOMPLETE (exit 3): 1 refs_unnameable"),
                "{}",
                r.err()
            );
        }
    }
    let mut last = env(vec![], true, None, vec![un.clone()], None);
    last["before"] = json!(1);
    let (r, b, _) = run_script(
        vec![
            ok(env(
                vec![row("a.md")],
                false,
                k_limit(),
                vec![un.clone()],
                Some("c1"),
            )),
            ok(last),
        ],
        false,
        &["-q", "--all-refs", "-g", "!*.md", "hit"],
    );
    assert_eq!(b.len(), 2);
    if r.code != 3 {
        wrong.push(format!("-q: exit {}: {}", r.code, r.err()));
    }
    // A row the filter keeps is a hit: the entry stays informational.
    let (r, _, _) = run_script(
        vec![ok(env(
            vec![row("a.md"), row("b.go")],
            true,
            None,
            vec![un.clone()],
            None,
        ))],
        false,
        &["--all-refs", "-g", "!*.md", "hit"],
    );
    assert_eq!(r.code, 0, "{}", r.err());
    assert!(
        wrong.is_empty(),
        "a filtered-out answer over unnameable refs:\n{}",
        wrong.join("\n")
    );
}

fn pending(hint: &str) -> Value {
    json!({"reason": "perm_stale", "scope": {}, "count": 1,
           "suggested": {"param": "scope", "hint": hint}})
}

/// R133 (R131 design review (d) 3): an empty, incomplete answer whose
/// cause is a host-level `perm_stale` shows the server's pending line, so
/// a member sees why nothing came back. The line is host text, escaped; a
/// complete answer's output does not change; a hit keeps its output; and
/// no repository name is printed (the entry names none).
#[test]
fn lfrg_prints_pending_hint_on_empty_incomplete_answer() {
    let hint = "host gl: permissions not yet probed for this principal; retry later";
    let (r, _, _) = run_script(
        vec![ok(env(vec![], false, None, vec![pending(hint)], None))],
        false,
        &["hit"],
    );
    assert_eq!(r.code, 3, "{}", r.err());
    assert!(r.out.is_empty());
    let err = r.err();
    assert!(err.contains(&format!("note: {hint}")), "{err}");
    assert!(err.contains("INCOMPLETE (exit 3)"), "{err}");
    assert!(!err.contains("h/r"), "{err}");
    // Untrusted host text is escaped.
    let (r, _, _) = run_script(
        vec![ok(env(
            vec![],
            false,
            None,
            vec![pending("host gl: \x1b[31mred\x1b]52;c;aGk=\x07")],
            None,
        ))],
        false,
        &["hit"],
    );
    assert!(
        !r.err().contains('\x1b') && !r.err().contains('\x07'),
        "{:?}",
        r.err()
    );
    assert!(r.err().contains("note: host gl: "), "{}", r.err());
    // With a hit the output is as before: no pending line.
    let (r, _, _) = run_script(
        vec![ok(env(
            vec![row("a")],
            false,
            None,
            vec![pending(hint)],
            None,
        ))],
        false,
        &["hit"],
    );
    assert!(!r.err().contains("note:"), "{}", r.err());
    // A complete empty answer prints no pending line.
    let (r, _, _) = run_script(
        vec![ok(env(vec![], true, None, vec![], None))],
        false,
        &["hit"],
    );
    assert_eq!(r.code, 1);
    assert!(!r.err().contains("note:"), "{}", r.err());
    // --why already lists the entry: it is not repeated.
    let (r, _, _) = run_script(
        vec![ok(env(vec![], false, None, vec![pending(hint)], None))],
        false,
        &["--why", "hit"],
    );
    assert_eq!(r.err().matches(hint).count(), 1, "{}", r.err());
}

/// R133 review L3: the pending line is host text, and it stays escaped
/// under `--raw` too (the reviewer expected raw to pass it through; the
/// code is stricter, and this pins that).
#[test]
fn lfrg_escapes_the_pending_hint_under_raw_too() {
    let (r, _, _) = run_script(
        vec![ok(env(
            vec![],
            false,
            None,
            vec![pending("host gl: \x1b[31mred")],
            None,
        ))],
        false,
        &["--raw", "hit"],
    );
    assert_eq!(r.code, 3, "{}", r.err());
    assert!(r.err().contains("note: host gl: "), "{:?}", r.err());
    assert!(!r.err().contains('\x1b'), "{:?}", r.err());
}

/// R123 (absence audit A5, D37): inside the server's lag bound an answer
/// over a lagging repo is complete, so the lag is the only sign that the
/// newest commits were not searched. The footer names it for a hit and
/// for "no match" (exit 1), and `--json`'s summary carries the figure.
#[test]
fn the_footer_names_a_nonzero_index_lag() {
    let lagging = |rows: Vec<Value>| {
        let mut e = env(rows, true, None, vec![], None);
        e["index_lag_s"] = json!(12);
        ok(e)
    };
    for (rows, code) in [(vec![row("a")], 0), (vec![], 1)] {
        let (r, _, _) = run_script(vec![lagging(rows.clone())], false, &["hit"]);
        assert_eq!(r.code, code, "{}", r.err());
        assert!(
            r.err()
                .starts_with("lfrg: complete · default branches · index lag 12 s"),
            "{}",
            r.err()
        );
        let (r, _, _) = run_script(vec![lagging(rows)], false, &["--json", "hit"]);
        assert_eq!(r.code, code, "{}", r.err());
        let summary: Value = r
            .out()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .find(|v| v["type"] == "summary")
            .unwrap();
        assert_eq!(
            summary["data"]["lanternfish"]["index_lag_s"],
            json!(12),
            "{summary}"
        );
    }
}

/// R175 (review M1): an empty answer made incomplete by the quick start's
/// `setup_skipped` entry exits 3 and shows its hint (which names no
/// directory) as a note, escaped.
#[test]
fn lfrg_notes_setup_skipped_on_an_empty_incomplete_answer() {
    let hint = "the quick start's scan skipped 2 directories that may hold repositories";
    let entry = |h: &str| {
        json!({"reason": "setup_skipped", "scope": {}, "count": 2,
               "suggested": {"param": "scope", "hint": h}})
    };
    let (r, _, _) = run_script(
        vec![ok(env(vec![], false, None, vec![entry(hint)], None))],
        false,
        &["hit"],
    );
    assert_eq!(r.code, 3, "{}", r.err());
    assert!(r.out.is_empty());
    let err = r.err();
    assert!(err.contains(&format!("note: {hint}")), "{err}");
    assert!(err.contains("INCOMPLETE (exit 3)"), "{err}");
    let (r, _, _) = run_script(
        vec![ok(env(
            vec![],
            false,
            None,
            vec![entry("x\x1b[31my")],
            None,
        ))],
        false,
        &["hit"],
    );
    assert!(!r.err().contains('\x1b'), "{:?}", r.err());
    assert!(r.err().contains("note: x"), "{}", r.err());
}
