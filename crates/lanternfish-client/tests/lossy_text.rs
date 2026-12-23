//! A file that is not UTF-8: `lfrg` prints U+FFFD for the bytes it cannot
//! show, and says so on stderr; a query that holds the character gets a
//! note. Neither changes the exit code or stdout.

mod support;

use std::path::Path;
use std::sync::OnceLock;

use lanternfish_core::{HashAlgo, Manifest, RefEntry, RepoEntry};
use support::*;

fn server() -> &'static String {
    static S: OnceLock<String> = OnceLock::new();
    S.get_or_init(|| {
        let dir = tmp();
        let m = Manifest {
            format_version: 1,
            tier: "client".into(),
            repos: vec![mirror(dir.path())],
        };
        m.validate().unwrap();
        let snap = build_index(&m, &dir.path().join("idx"));
        let vis = visibility(serde_json::json!({"principals": {"alice": ["h/*"]}}));
        let url = serve(core(&snap, vis), Default::default());
        till_exit(dir);
        url
    })
}

fn mirror(root: &Path) -> RepoEntry {
    let work = root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q"]);
    std::fs::write(work.join("latin.txt"), b"caf\xe9 LATINMARK\n").unwrap();
    std::fs::write(work.join("ctx.txt"), b"caf\xe9\nCTXMARK\nplain\n").unwrap();
    std::fs::write(work.join("plain.txt"), b"PLAINMARK\n").unwrap();
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-qm", "main"]);
    git(&work, &["branch", "-M", "main"]);
    let m = root.join("m.git");
    git(
        root,
        &[
            "clone",
            "-q",
            "--mirror",
            work.to_str().unwrap(),
            m.to_str().unwrap(),
        ],
    );
    RepoEntry {
        repo_id: "h/enc".into(),
        host: "h".into(),
        clone_url: "https://h.invalid/enc.git".into(),
        mirror_path: m.clone(),
        hash_algo: HashAlgo::default(),
        default_branch: "refs/heads/main".into(),
        refs: vec![RefEntry {
            commit: git(&m, &["rev-parse", "refs/heads/main"]),
            root_tree: git(&m, &["rev-parse", "refs/heads/main^{tree}"]),
            name: "refs/heads/main".into(),
        }],
    }
}

#[test]
fn altered_text_and_a_query_with_the_character_are_noted() {
    let s = server();
    let r = lfrg(s, ALICE, false, &["LATINMARK"]);
    assert_eq!(r.code, 0, "{}", r.err());
    assert!(r.out().contains("caf\u{FFFD} LATINMARK"), "{}", r.out());
    assert!(r.err().contains("not valid UTF-8"), "{}", r.err());
    let r = lfrg(s, ALICE, false, &["PLAINMARK"]);
    assert_eq!(r.code, 0, "{}", r.err());
    assert!(!r.err().contains("UTF-8"), "{}", r.err());
    // The copied line: no match, a complete answer, and why.
    let r = lfrg(s, ALICE, false, &["-F", "caf\u{FFFD} LATINMARK"]);
    assert_eq!(r.code, 1, "{}", r.err());
    assert!(r.err().contains("the query holds U+FFFD"), "{}", r.err());
}

/// The server marks a row for all the lines it sent. The note is about the
/// text printed: not a context line the options left out, nor the rest of a
/// line under `-o`.
#[test]
fn only_printed_text_is_noted() {
    let s = server();
    for (args, noted) in [
        (&["-A1", "CTXMARK"][..], false),
        (&["-B1", "CTXMARK"], true),
        (&["--json", "-A1", "CTXMARK"], false),
        (&["--json", "-B1", "CTXMARK"], true),
        (&["-o", "LATINMARK"], false),
        (&["-o", "caf.+ LATINMARK"], true),
        (&["--vimgrep", "LATINMARK"], true),
    ] {
        let r = lfrg(s, ALICE, false, args);
        assert_eq!(r.code, 0, "{args:?}: {}", r.err());
        assert_eq!(r.out().contains('\u{FFFD}'), noted, "{args:?}: {}", r.out());
        assert_eq!(
            r.err().contains("not valid UTF-8"),
            noted,
            "{args:?}: {}",
            r.err()
        );
    }
}

/// One page with one row of altered text, as the server marks it.
fn altered_row(path: &str) -> serde_json::Value {
    let mut r = row(path);
    r["lines"] = serde_json::json!([[1, "x hit \u{FFFD}"]]);
    r["text_lossy"] = serde_json::json!(true);
    r
}

const ALTERED: &str = "bytes that are not valid UTF-8";

/// `--json=envelope` prints whole pages: a marked row that is printed is
/// noted on stderr, and stdout is the server's JSON, byte for byte.
#[test]
fn an_envelope_with_altered_text_is_noted_on_stderr() {
    let mut context = altered_row("ctx");
    context["lines"] = serde_json::json!([[1, "x hit"]]);
    context["context"] = serde_json::json!([[2, "\u{FFFD}"]]);
    let mut real = altered_row("real");
    real.as_object_mut().unwrap().remove("text_lossy");
    for (rows, args, noted) in [
        (vec![altered_row("a")], &["hit"][..], true),
        (vec![context], &["hit"], true),
        // The character is the file's own.
        (vec![real], &["hit"], false),
        (vec![row("plain")], &["hit"], false),
    ] {
        let page = env(rows, true, None, vec![], None);
        let args = [&["--json=envelope"], args].concat();
        let (r, _, _) = run_script(vec![ok(page.clone())], false, &args);
        assert_eq!(r.code, 0, "{}", r.err());
        assert_eq!(r.out(), format!("{page}\n"));
        let n = r.err().matches(ALTERED).count();
        assert_eq!(n, usize::from(noted), "{page}: {}", r.err());
    }
    // A row the client's own filter left out is not printed.
    let page = env(
        vec![altered_row("a.md"), row("b.rs")],
        true,
        None,
        vec![],
        None,
    );
    let args = ["--json=envelope", "-g", "!*.md", "hit"];
    let (r, _, _) = run_script(vec![ok(page)], false, &args);
    assert!(!r.out().contains("a.md"), "{}", r.out());
    assert!(!r.err().contains(ALTERED), "{}", r.err());
}

/// On a pipe the first page is already printed when a later one fails: the
/// notes on it are printed too, before the error, and the exit code stays.
#[test]
fn a_failure_on_a_later_page_keeps_the_notes_of_what_was_printed() {
    use serde_json::json;
    let mut first = altered_row("a");
    first["cut_lines"] = json!(1);
    let k = json!({"kind": "k_limit"});
    let mut first = env(vec![first], false, Some(k), vec![], Some("c1"));
    first["query_note"] = json!("QUERYNOTE");
    let mut moved = env(vec![row("b")], true, None, vec![], None);
    moved["generation"] = json!("v1:other");
    let mut no_rows = env(vec![], true, None, vec![], None);
    no_rows["results"] = json!("x");
    let mut spans = row("b");
    spans["spans"] = json!([[[2, 500]]]);
    let error = |code: &str| json!({"error": {"code": code}});
    let cases = [
        (status(500, error("internal"), vec![]), 2, "internal"),
        (status(401, json!({}), vec![]), 2, "401"),
        (status(200, json!([]), vec![]), 2, "not a JSON object"),
        (
            status(409, error("snapshot_expired"), vec![]),
            2,
            "older state",
        ),
        (status(422, error("incomplete"), vec![]), 3, "exit 3"),
        (ok(moved), 2, "two index states"),
        (ok(no_rows), 2, "malformed answer"),
        (
            ok(env(vec![spans], true, None, vec![], None)),
            2,
            "malformed spans",
        ),
    ];
    for (reply, code, why) in cases {
        for args in [
            &["hit"][..],
            &["--json", "hit"],
            &["--json=envelope", "hit"],
        ] {
            let (r, _, _) = run_script(vec![ok(first.clone()), reply.clone()], false, args);
            let err = r.err();
            assert_eq!(r.code, code, "{args:?} {why}: {err}");
            assert!(r.out().contains('\u{FFFD}'), "{args:?} {why}: {}", r.out());
            let at = |s: &str| {
                assert_eq!(err.matches(s).count(), 1, "{args:?} {why}: {s:?} in {err}");
                err.find(s).unwrap()
            };
            let end = at(why);
            assert!(at(ALTERED) < end, "{args:?} {why}: {err}");
            assert!(at("QUERYNOTE") < end, "{args:?} {why}: {err}");
            if args[0] != "--json=envelope" {
                assert!(at("1 lines shown were cut") < end, "{args:?} {why}: {err}");
            }
        }
        if why == "older state" {
            continue; // a terminal starts over (exit_codes.rs)
        }
        // A terminal holds its rows until the last page: nothing was
        // printed, so nothing is noted.
        let (r, _, _) = run_script(vec![ok(first.clone()), reply], true, &["hit"]);
        assert_eq!(r.code, code, "{why}: {}", r.err());
        assert_eq!(r.out(), "", "{why}");
        assert!(!r.err().contains("note:"), "{why}: {}", r.err());
    }
}

/// The character may be the file's own: only a row the server marked is
/// noted, in every form that prints text.
#[test]
fn a_row_the_server_did_not_mark_is_not_noted() {
    let mut real = altered_row("real");
    real.as_object_mut().unwrap().remove("text_lossy");
    for args in [
        &["hit"][..],
        &["--json", "hit"],
        &["--vimgrep", "hit"],
        &["-o", "hit.*"],
    ] {
        for (r, noted) in [(altered_row("a"), true), (real.clone(), false)] {
            let mut r = r;
            if args[0] == "-o" {
                r["spans"] = serde_json::json!([[[2, 9]]]);
            }
            let page = env(vec![r], true, None, vec![], None);
            let (r, _, _) = run_script(vec![ok(page)], false, args);
            assert_eq!(r.code, 0, "{args:?}: {}", r.err());
            assert!(r.out().contains('\u{FFFD}'), "{args:?}: {}", r.out());
            assert_eq!(r.err().contains(ALTERED), noted, "{args:?}: {}", r.err());
        }
    }
}
