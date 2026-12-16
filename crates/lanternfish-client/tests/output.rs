//! Output shapes against rg itself (design §5): `tests/data/rg-output.json`
//! holds rg 16's piped output for 29 flag sets over three files. Served
//! from one repository, lfrg's output must equal rg's byte for byte once
//! the `REPO/` prefix is removed, with the same exit code.
//!
//! Then what rg cannot be compared on: terminal defaults, colour, the
//! `REPO@REF:PATH` prefix, `--json`, notes, refusals and help.

mod support;

use std::sync::OnceLock;

use serde_json::Value;
use support::*;

const PREFIX: &str = "h/acme/out/";

fn golden() -> &'static Value {
    static G: OnceLock<Value> = OnceLock::new();
    G.get_or_init(|| serde_json::from_str(include_str!("data/rg-output.json")).unwrap())
}

fn server() -> &'static String {
    static S: OnceLock<String> = OnceLock::new();
    S.get_or_init(|| {
        let dir = tmp();
        let files: Files = golden()["files"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(p, body)| {
                let p: &'static str = Box::leak(p.clone().into_boxed_str());
                (p, body.as_str().unwrap().as_bytes().to_vec())
            })
            .collect();
        let m = make_corpus(dir.path(), &[("h/acme/out", "main", vec![("main", files)])]);
        let snap = build_index(&m, &dir.path().join("idx"));
        let vis = visibility(
            serde_json::json!({"principals": {"alice": ["h/acme/*"], "bob": ["h/acme/*"]}}),
        );
        let url = serve(core(&snap, vis), Default::default());
        till_exit(dir);
        url
    })
}

/// lfrg's output with the repository prefix removed wherever a path
/// starts (line starts, and after a NUL).
fn strip(out: &str) -> String {
    let mut s = String::new();
    for line in out.split_inclusive(['\n', '\0']) {
        s.push_str(line.strip_prefix(PREFIX).unwrap_or(line));
    }
    s
}

#[test]
fn piped_output_equals_rgs() {
    let url = server();
    let mut bad = Vec::new();
    for c in golden()["cases"].as_array().unwrap() {
        let args: Vec<&str> = c["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap())
            .collect();
        let r = lfrg(url, ALICE, false, &args);
        let want = c["stdout"].as_str().unwrap();
        let code = c["exit"].as_i64().unwrap() as i32;
        let got = strip(&r.out());
        if got != want || r.code != code {
            bad.push(format!(
                "{args:?}: exit {} (rg {code}); {}\n  rg:   {want:?}\n  lfrg: {got:?}",
                r.code,
                r.err().trim_end()
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn a_terminal_gets_headings_line_numbers_and_colour() {
    let url = server();
    let r = lfrg(url, ALICE, true, &["--color", "never", "HttpClient"]);
    assert_eq!(r.code, 0);
    assert_eq!(
        r.out(),
        "h/acme/out/Makefile\n1:all: HttpClient\n\nh/acme/out/src/a.go\n2:// HttpClient is here\n3:func NewHttpClient() {}\n8:HttpClient again HttpClient\n"
    );
    let r = lfrg(url, ALICE, true, &["-m", "1", "HttpClient"]);
    assert_eq!(
        r.out(),
        "\x1b[35mh/acme/out/Makefile\x1b[0m\n\x1b[32m1\x1b[0m:all: \x1b[1;31mHttpClient\x1b[0m\n\n\
         \x1b[35mh/acme/out/src/a.go\x1b[0m\n\x1b[32m2\x1b[0m:// \x1b[1;31mHttpClient\x1b[0m is here\n"
    );
    // --color always on a pipe; never on a terminal.
    let r = lfrg(
        url,
        ALICE,
        false,
        &["--color", "always", "-l", "HttpClient"],
    );
    assert_eq!(
        r.out(),
        "\x1b[35mh/acme/out/Makefile\x1b[0m\n\x1b[35mh/acme/out/src/a.go\x1b[0m\n"
    );
}

#[test]
fn refs_change_the_prefix() {
    let url = server();
    let r = lfrg(url, ALICE, false, &["-n", "--refs", "main", "FOO"]);
    assert_eq!(r.code, 0, "{}", r.err());
    assert_eq!(r.out(), "h/acme/out@refs/heads/main:src/b.txt:2:FOO\n");
    assert!(r.err().contains("complete · refs main"), "{}", r.err());
    let r = lfrg(url, ALICE, false, &["-n", "--all-refs", "FOO"]);
    assert_eq!(r.out(), "h/acme/out@refs/heads/main:src/b.txt:2:FOO\n");
    assert!(r.err().contains("complete · all refs"), "{}", r.err());
}

#[test]
fn json_has_rgs_messages_and_the_envelope_fields() {
    let url = server();
    let r = lfrg(url, ALICE, false, &["--json", "-e", "HttpClient"]);
    assert_eq!(r.code, 0, "{}", r.err());
    let msgs: Vec<Value> = r
        .out()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let kinds: Vec<&str> = msgs.iter().map(|m| m["type"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        [
            "begin", "match", "end", "begin", "match", "match", "match", "end", "summary"
        ]
    );
    assert_eq!(msgs[0]["data"]["path"]["text"], "h/acme/out/Makefile");
    assert_eq!(msgs[0]["data"]["lanternfish"]["repo"], "h/acme/out");
    assert_eq!(msgs[0]["data"]["lanternfish"]["path"], "Makefile");
    let m = &msgs[6]["data"];
    assert_eq!(m["line_number"], 8);
    assert_eq!(m["lines"]["text"], "HttpClient again HttpClient\n");
    assert_eq!(m["absolute_offset"], Value::Null);
    assert_eq!(
        m["submatches"],
        serde_json::json!([
            {"match": {"text": "HttpClient"}, "start": 0, "end": 10},
            {"match": {"text": "HttpClient"}, "start": 17, "end": 27}
        ])
    );
    let s = &msgs[8]["data"];
    assert_eq!(s["lanternfish"]["complete"], true);
    assert_eq!(s["stats"]["matched_lines"], 4);
    assert_eq!(s["stats"]["matches"], 5);
    // --json=envelope: the pages as the server sent them.
    let r = lfrg(url, ALICE, false, &["--json=envelope", "-l", "HttpClient"]);
    let v: Value = serde_json::from_str(r.out().lines().next().unwrap()).unwrap();
    assert_eq!(v["complete"], true);
    assert_eq!(v["results"].as_array().unwrap().len(), 2);
    // rg's --json does not combine with -l.
    assert_eq!(lfrg(url, ALICE, false, &["--json", "-l", "x"]).code, 2);
}

#[test]
fn refused_flags_name_a_reason_and_send_nothing() {
    let url = server();
    for (args, word) in [
        (&["-v", "x"][..], "invert"),
        (&["-P", "x"], "look-around"),
        (&["-U", "x"], "span lines"),
        (&["--pre", "cat", "x"], "--pre"),
        (&["-r", "y", "x"], "--replace"),
        (&["-z", "x"], "archives"),
        (&["--count-matches", "x"], "matching lines"),
        (&["-C", "6", "x"], "at most 5"),
        (&["--frobnicate", "x"], "unexpected argument"),
        (&["-m", "0", "x"], "-m 0"),
        (&[""], "empty pattern"),
        (&[][..], "no pattern"),
        (&["-l", "-c", "x"], "pick one"),
        (&["--order", "rank", "--sort", "path", "x"], "disagree"),
    ] {
        let r = lfrg(url, ALICE, false, args);
        assert_eq!(r.code, 2, "{args:?}");
        assert!(r.err().contains(word), "{args:?}: {}", r.err());
        assert!(r.out.is_empty(), "{args:?}");
        assert!(r.requests.is_empty(), "{args:?}");
    }
    let r = lfrg(url, ALICE, true, &["--raw", "x"]);
    assert_eq!(r.code, 2);
}

#[test]
fn notes_go_to_stderr_and_change_nothing_else() {
    let url = server();
    let a = lfrg(url, ALICE, false, &["--hidden", "-u", "-n", "FOO"]);
    let b = lfrg(url, ALICE, false, &["-n", "FOO"]);
    assert_eq!(a.out, b.out);
    assert_eq!(a.code, b.code);
    assert!(
        a.err()
            .contains("--hidden, --no-ignore and -u have no effect"),
        "{}",
        a.err()
    );
    let r = lfrg(url, ALICE, false, &["-i", "é"]);
    assert!(r.err().contains("ASCII letters only"), "{}", r.err());
    // -q prints nothing at all when it finds a certain match.
    let r = lfrg(url, ALICE, false, &["-q", "FOO"]);
    assert_eq!((r.code, r.out.len(), r.err.len()), (0, 0, 0));
    // --no-footer drops only the complete footer.
    let r = lfrg(url, ALICE, false, &["--no-footer", "FOO"]);
    assert!(r.err.is_empty(), "{}", r.err());
}

#[test]
fn help_version_and_type_list() {
    let url = server();
    let r = lfrg(url, ALICE, false, &["--help"]);
    assert_eq!(r.code, 0);
    assert!(
        r.out()
            .contains("Exit codes: 0 match found, 1 no match, 2 error, 3 incomplete"),
        "{}",
        r.out()
    );
    assert!(r.out().contains("cannot be split back"));
    assert!(r.out().contains("closes the pipe early"));
    assert!(
        r.out()
            .contains("The footer is the last `lfrg:` line on stderr")
    );
    let r = lfrg(url, ALICE, false, &["--version"]);
    assert_eq!(r.code, 0);
    assert!(r.out().starts_with("lfrg "));
    let r = lfrg(url, ALICE, false, &["--type-list"]);
    assert_eq!(r.code, 0);
    assert!(r.out().contains("rust: *.rs\n"));
    assert!(r.requests.is_empty());
}
