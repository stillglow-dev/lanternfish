//! Regression tests for the lfrg audit findings.
//! R113: one test per fix, each failing without it.
//! Auth findings (L4, L5) are in `tests/auth.rs`.

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use lanternfish_client::transport::{Reply, Transport, TransportError};
use serde_json::{Value, json};
use support::*;

fn no_default(repo: &str) -> Value {
    json!({"reason": "no_visible_default", "scope": {"repo": repo},
           "suggested": {"param": "refs", "hint": "visible refs: refs/heads/dev"}})
}

fn one(rows: Vec<Value>) -> Vec<Reply> {
    vec![ok(env(rows, true, None, vec![], None))]
}

// ---- H1: a comma never narrows the server's scope ----

/// `-g` with a comma outside braces: the server's `scope.path` would read
/// it as two alternatives, so the glob is filtered on the client alone.
#[test]
fn h1_a_glob_with_a_top_level_comma_is_not_sent_to_the_server() {
    // The probe's shape: the named file and the two decoys a narrowed
    // union `{**/a,b.txt}` would select instead.
    let page = || one(vec![row("docs/a,b.txt"), row("docs/a"), row("b.txt")]);
    for (g, kept) in [
        ("a,b.txt", true),
        ("docs/a,b.txt", true),
        ("[,]b.txt", false),
        ("x{y,z}a,b.txt", false),
    ] {
        let (r, b, _) = run_script(page(), false, &["-g", g, "hit"]);
        // The exact request: no scope at all (no repos, no path).
        assert_eq!(b.len(), 1, "{g}");
        assert_eq!(
            b[0].get("scope"),
            None,
            "{g}: a narrowed glob was sent: {}",
            b[0]
        );
        let (code, out) = if kept {
            (0, "h/r/docs/a,b.txt:x hit\n")
        } else {
            (1, "")
        };
        assert_eq!(r.code, code, "{g}: {}", r.err());
        assert_eq!(r.out(), out, "{g}: the decoys must not print");
    }
    // A comma inside braces is the union rg means: still sent.
    let (r, b, _) = run_script(one(vec![row("a.txt")]), false, &["-g", "{a,b}.txt", "hit"]);
    assert_eq!(b[0]["scope"]["path"], json!("{**/{a,b}.txt}"));
    assert_eq!(r.code, 0, "{}", r.err());
    // One comma glob among several: the whole union stays on the client.
    let (_, b, _) = run_script(one(vec![]), false, &["-g", "*.go", "-g", "a,b", "hit"]);
    assert_eq!(b[0]["scope"]["path"], Value::Null);
}

/// A positional path with a comma cannot be carried in `scope.path`
/// (globs have no escape): refused with exit 2 before any request, in
/// either reading (path, or REPO/PATH).
#[test]
fn h1_a_positional_with_a_comma_is_refused() {
    for p in ["docs/a,b.txt", "a,b", "h/r/a,b.txt", "h/a,b/x"] {
        // Scripted as the probe's server answered (the decoys), so a
        // client that sends the narrowed leg A path or leg B REST path
        // prints them.
        let decoys = (0..30)
            .map(|_| {
                ok(env(
                    vec![row("docs/a"), row("b.txt")],
                    true,
                    None,
                    vec![],
                    None,
                ))
            })
            .collect();
        let (r, b, _) = run_script(decoys, false, &["hit", p]);
        assert_eq!(r.code, 2, "{p}: {}", r.err());
        // The exact requests: none, for leg A's path and every leg B
        // (repository, REST) split alike.
        assert!(b.is_empty(), "{p}: refused before any request: {b:?}");
        assert!(r.out.is_empty(), "{p}: the decoys must not print");
        assert!(r.err().contains("comma"), "{p}: {}", r.err());
        assert!(r.err().contains("-g"), "{p}: {}", r.err());
    }
    // With --repo too.
    let (r, b, _) = run_script(vec![], false, &["--repo", "h/r", "hit", "a,b.txt"]);
    assert_eq!(r.code, 2, "{}", r.err());
    assert!(b.is_empty());
}

fn comma_server() -> &'static String {
    static S: OnceLock<String> = OnceLock::new();
    S.get_or_init(|| {
        let dir = tmp();
        let files: Files = vec![
            ("docs/a,b.txt", b"needle\n".to_vec()),
            // Decoys: what a comma-split scope selects instead.
            ("docs/a", b"needle\n".to_vec()),
            ("b.txt", b"needle\n".to_vec()),
            ("dir,x/inner.txt", b"needle\n".to_vec()),
        ];
        let m = make_corpus(
            dir.path(),
            &[("h/acme/commas", "main", vec![("main", files)])],
        );
        let snap = build_index(&m, &dir.path().join("idx"));
        let vis = visibility(json!({"principals": {"alice": ["h/acme/*"]}}));
        let url = serve(core(&snap, vis), Default::default());
        till_exit(dir);
        url
    })
}

/// End to end against the real server: a file named `a,b.txt` is found by
/// `-g`, and the globs the refusal suggests find what the positional
/// meant (a file, and a directory).
#[test]
fn h1_end_to_end_a_comma_file_is_found() {
    let url = comma_server();
    for (args, want) in [
        (&["-l", "-g", "a,b.txt", "needle"][..], "docs/a,b.txt"),
        (&["--files", "-g", "a,b.txt"], "docs/a,b.txt"),
        (&["-l", "-g", "/docs/a,b.txt", "needle"], "docs/a,b.txt"),
        (&["-l", "-g", "/dir,x/**", "needle"], "dir,x/inner.txt"),
    ] {
        let r = lfrg(url, ALICE, false, args);
        assert_eq!(r.code, 0, "{args:?}: {}", r.err());
        // Exactly the named file: neither decoy.
        assert_eq!(r.out(), format!("h/acme/commas/{want}\n"), "{args:?}");
        assert_eq!(r.requests.len(), 1, "{args:?}");
        let body: Value = serde_json::from_str(&r.requests[0].2).unwrap();
        let narrowed = match args[0] {
            "--files" => body["pattern"] != json!("**"),
            _ => body.get("scope").is_some(),
        };
        // Every glob here holds a top-level comma: none goes to the server.
        assert!(!narrowed, "{args:?}: {body}");
    }
    // Positionals, read as a path (leg A) and as REPO/PATH (leg B):
    // refused before any request, nothing printed (the probe printed the
    // decoys with exit 0).
    for p in [
        "docs/a,b.txt",
        "acme/commas/docs/a,b.txt",
        "h/acme/commas/docs/a,b.txt",
    ] {
        let r = lfrg(url, ALICE, false, &["needle", p]);
        assert_eq!(r.code, 2, "{p}: {}", r.err());
        assert!(r.out.is_empty(), "{p}: {}", r.out());
        assert!(r.requests.is_empty(), "{p}: {:?}", r.requests);
    }
    let r = lfrg(url, ALICE, false, &["needle", "docs/a,b.txt"]);
    assert!(r.err().contains("-g '/docs/a,b.txt'"), "{}", r.err());
}

// ---- M1: --json=envelope shows what the exit code counted ----

#[test]
fn m1_envelope_rows_follow_the_client_filter() {
    let (r, _, _) = run_script(
        one(vec![row("README.md")]),
        false,
        &["--json=envelope", "-g", "!*.md", "hit"],
    );
    assert_eq!(r.code, 1, "{}", r.err());
    let v: Value = serde_json::from_str(r.out().lines().next().unwrap()).unwrap();
    assert_eq!(v["results"], json!([]), "{}", r.out());
    // The probe's case: -g '*.md' -g '!README.md' with only README.md.
    let (r, _, _) = run_script(
        one(vec![row("README.md")]),
        false,
        &["--json=envelope", "-g", "*.md", "-g", "!README.md", "hit"],
    );
    assert_eq!(r.code, 1, "{}", r.err());
    let v: Value = serde_json::from_str(r.out().lines().next().unwrap()).unwrap();
    assert_eq!(v["results"], json!([]), "{}", r.out());
    // And a kept row is shown.
    let (r, _, _) = run_script(
        one(vec![row("README.md"), row("src/a.rs")]),
        false,
        &["--json=envelope", "-g", "!*.md", "hit"],
    );
    assert_eq!(r.code, 0, "{}", r.err());
    let v: Value = serde_json::from_str(r.out().lines().next().unwrap()).unwrap();
    assert_eq!(v["results"].as_array().unwrap().len(), 1);
    assert_eq!(v["results"][0]["path"], "src/a.rs");
}

// ---- M2: a named repository left unsearched is a shortfall ----

#[test]
fn m2_a_named_repository_with_a_hidden_default_is_incomplete() {
    for (rows, args) in [
        (vec![], &["--repo", "h/x", "--repo", "h/y", "hit"][..]),
        (vec![], &["-q", "--repo", "h/x", "--repo", "h/y", "hit"]),
        (vec![row("a")], &["--repo", "h/x", "--repo", "h/y", "hit"]),
        (
            vec![row("a")],
            &["-q", "--repo", "h/x", "--repo", "h/y", "hit"],
        ),
    ] {
        let (r, _, _) = run_script(
            vec![ok(env(
                rows.clone(),
                true,
                None,
                vec![no_default("h/x")],
                None,
            ))],
            false,
            args,
        );
        assert_eq!(r.code, 3, "{args:?} {rows:?}: {}", r.err());
        assert!(
            r.err().contains(
                "`h/x` resolved to a repository whose default branch you cannot see; not searched"
            ),
            "{args:?}: {}",
            r.err()
        );
        // Nothing beyond what leg B says: not the server's hint.
        assert!(!r.err().contains("refs/heads/dev"), "{}", r.err());
    }
    // The same answer without --repo stays informational (exit 1).
    let (r, _, _) = run_script(
        vec![ok(env(vec![], true, None, vec![no_default("h/x")], None))],
        false,
        &["hit"],
    );
    assert_eq!(r.code, 1, "{}", r.err());
}

/// A closed pipe after a row: a named repository already seen unsearched
/// makes it 3, not 0.
#[test]
fn m2_a_closed_pipe_counts_the_unsearched_repository() {
    let s = Arc::new(Script {
        replies: std::sync::Mutex::new(vec![
            ok(env(
                vec![row("a")],
                false,
                Some(json!({"kind": "k_limit"})),
                vec![no_default("h/x")],
                Some("c1"),
            )),
            ok(env(vec![row("b")], true, None, vec![], None)),
        ]),
        bodies: std::sync::Mutex::new(vec![]),
    });
    let mut sys = Mem {
        fake: Some(s),
        pipe: Some(Pipe {
            cap: 3,
            buf: vec![],
        }),
        ..Mem::default()
    };
    sys.env
        .insert("LANTERNFISH_SERVER".into(), "https://s.example.test".into());
    sys.env.insert("LANTERNFISH_TOKEN".into(), "T".into());
    let r = lfrg_with(&mut sys, &["--repo", "h/x", "--repo", "h/y", "hit"]);
    assert_eq!(r.code, 3, "{}", r.err());
}

// ---- M3: the D3 note covers ASCII letters rg folds beyond ASCII ----

#[test]
fn m3_the_ascii_fold_note_for_letters_with_non_ascii_case_variants() {
    const NOTE: &str = "folds ASCII letters only (D3)";
    for (args, noted) in [
        (&["-i", "class"][..], true),    // s ~ U+017F
        (&["-i", "kind"], true),         // k ~ U+212A
        (&["-i", "K"], true),            // K ~ U+212A
        (&["-i", "[a-z]x"], true),       // the range holds s and k
        (&["-i", "-F", "is.x"], true),   // -F: every character
        (&["-S", "ask"], true),          // smart case, insensitive
        (&["-i", "é"], true),            // non-ASCII, as before
        (&["-i", "abc"], false),         // no such letter
        (&[r"-i", r"\s+x"], false),      // \s is a class, not the letter
        (&["-S", "Ask"], false),         // smart case, sensitive
        (&["class"], false),             // case-sensitive
        (&["-q", "-i", "class"], false), // never under -q
    ] {
        let (r, _, _) = run_script(one(vec![]), false, args);
        assert_eq!(r.code, 1, "{args:?}: exit unchanged");
        assert_eq!(r.err().contains(NOTE), noted, "{args:?}: {}", r.err());
    }
}

#[test]
fn m3_the_help_says_ignore_case_is_ascii_only() {
    let r = lfrg("https://s.example.test", "T", false, &["--help"]);
    assert_eq!(r.code, 0);
    let out = r.out();
    assert!(out.contains("U+017F"), "{out}");
    assert!(out.contains("U+212A"), "{out}");
}

// ---- L1, L2: a malformed 200 fails closed, never panics ----

#[test]
fn l1_l2_malformed_answers_exit_2() {
    let base = || {
        json!({"complete": true, "truncation_reason": null, "skipped": [], "cursor": null,
               "generation": "v1:g", "snapshot": "lfs1.s", "perm_as_of": "2026-01-01T00:00:00Z"})
    };
    let with = |k: &str, v: Value| {
        let mut e = base();
        e[k] = v;
        e
    };
    let good = row("a");
    let mut cases: Vec<(&str, Value)> = vec![
        ("no results", base()),
        ("results null", with("results", Value::Null)),
        ("results an object", with("results", json!({}))),
        ("a row not an object", with("results", json!([1]))),
    ];
    let mut bad_row = |name: &'static str, f: &dyn Fn(&mut Value)| {
        let mut r = good.clone();
        f(&mut r);
        cases.push((name, with("results", json!([r]))));
    };
    bad_row("no path", &|r| {
        r.as_object_mut().unwrap().remove("path");
    });
    bad_row("repo a number", &|r| r["repo"] = json!(7));
    bad_row("lines an object", &|r| r["lines"] = json!({}));
    bad_row("a line number a string", &|r| {
        r["lines"] = json!([["1", "x hit"]]);
        r["spans"] = Value::Null;
    });
    bad_row("a line text a number", &|r| {
        r["lines"] = json!([[1, 5]]);
        r["spans"] = Value::Null;
    });
    bad_row("a line of three", &|r| {
        r["lines"] = json!([[1, "x hit", 3]])
    });
    bad_row("a context entry malformed", &|r| {
        r["context"] = json!([["x", "ctx"]]);
    });
    // L2: a bad line number before a line with spans: the printer would
    // pair the first spans with the second line and slice off a char
    // boundary under -o.
    bad_row("spans misaligned by a bad line", &|r| {
        r["lines"] = json!([["x", "ab"], [2, "é"]]);
        r["spans"] = json!([[[1, 2]], [[0, 2]]]);
    });
    for (name, page) in cases {
        for args in [&["hit"][..], &["-o", "hit"], &["-q", "hit"]] {
            let (r, _, _) = run_script(vec![ok(page.clone())], false, args);
            assert_eq!(r.code, 2, "{name} {args:?}: {}", r.err());
        }
    }
    // Well-formed but odd line numbers (0, the largest, repeated, out of
    // order) never panic the printer, in any output form.
    for lines in [
        json!([[u64::MAX, "x hit"]]),
        // The largest line twice: the context separator's `prev + 1`.
        json!([[u64::MAX, "x hit"], [u64::MAX, "x hit"]]),
        json!([[0, "x hit"]]),
        json!([[3, "x hit"], [3, "x hit"]]),
        json!([[9, "x hit"], [2, "x hit"]]),
    ] {
        let mut odd = good.clone();
        odd["lines"] = lines.clone();
        odd["spans"] = Value::Null;
        odd["context"] = json!([[u64::MAX - 1, "ctx"], [0, "ctx"], [u64::MAX, "ctx"]]);
        for args in [
            &["-C", "1", "hit"][..],
            &["--json", "-C", "1", "hit"],
            &["--vimgrep", "hit"],
            &["-n", "--heading", "-A", "1", "hit"],
            &["--column", "hit"],
        ] {
            let (r, _, _) =
                run_script(vec![ok(with("results", json!([odd.clone()])))], false, args);
            assert_eq!(r.code, 0, "{lines} {args:?}: {}", r.err());
        }
    }
    // Controls: --count-by-repo rows carry no path; well-formed rows pass.
    let counts = with(
        "results",
        json!([{"repo": "h/r", "ref": "refs/heads/main", "match_count": 2}]),
    );
    let (r, _, _) = run_script(vec![ok(counts)], false, &["--count-by-repo", "hit"]);
    assert_eq!(r.code, 0, "{}", r.err());
    let (r, _, _) = run_script(one(vec![good]), false, &["-o", "hit"]);
    assert_eq!(r.code, 0, "{}", r.err());
}

// ---- L3: paging is capped ----

/// A server whose every page names a next one.
#[derive(Debug, Default)]
struct Endless {
    n: AtomicUsize,
}

/// The client's page cap (`search::MAX_PAGES`).
const CAP: usize = 100_000;

impl Transport for Endless {
    fn request(
        &self,
        _m: &str,
        _u: &str,
        _h: &[(&str, String)],
        _b: Option<&[u8]>,
    ) -> Result<Reply, TransportError> {
        let n = self.n.fetch_add(1, Ordering::Relaxed);
        assert!(n < CAP + 10, "the client kept paging past the cap");
        Ok(ok(env(
            vec![],
            false,
            Some(json!({"kind": "k_limit"})),
            vec![],
            Some("again"),
        )))
    }
}

#[test]
fn l3_endless_paging_stops_at_the_cap_with_exit_3() {
    let t = Arc::new(Endless::default());
    let mut sys = Mem {
        fake: Some(t.clone()),
        ..Mem::default()
    };
    sys.env
        .insert("LANTERNFISH_SERVER".into(), "https://s.example.test".into());
    sys.env.insert("LANTERNFISH_TOKEN".into(), "T".into());
    let r = lfrg_with(&mut sys, &["hit"]);
    assert_eq!(r.code, 3, "{}", r.err());
    assert_eq!(t.n.load(Ordering::Relaxed), CAP);
    assert!(
        r.err().contains("stopped after 100000 pages"),
        "{}",
        r.err()
    );
}

// ---- L7: plain http only to a literal loopback address ----

#[test]
fn l7_localhost_by_name_is_not_trusted_with_plain_http() {
    let (r, b, _) = run_script(vec![], false, &["--server", "http://localhost:8080", "hit"]);
    assert_eq!(r.code, 2, "{}", r.err());
    assert!(b.is_empty());
    assert!(!r.err().contains("SECRET-TOKEN-VALUE"));
    // R113 review L-1: the refusal says what to use instead.
    assert!(r.err().contains("use 127.0.0.1"), "{}", r.err());
}
