//! `-g`, `-t` and `-T` against rg itself (design §4.1a, §10; a design
//! caution: a glob that selects less than rg would be a
//! false negative).
//!
//! `tests/data/rg-globs.json` holds rg 16's own selection over a tricky
//! path set (braces and brackets in names, dots, spaces, non-ASCII,
//! `vendor` at several depths and as a file, dot-directories). Each case
//! must select exactly rg's files:
//! - on the client's filter alone ([`PathFilter::keep`]);
//! - end to end, `lfrg --files` and `lfrg -l` against the real server over
//!   a repository holding those paths, where positive unions go to the
//!   server's `scope.path` and everything else is filtered on the client.

mod support;

use std::sync::OnceLock;

use lanternfish_client::filter::PathFilter;
use serde_json::Value;
use support::*;

fn golden() -> &'static Value {
    static G: OnceLock<Value> = OnceLock::new();
    G.get_or_init(|| serde_json::from_str(include_str!("data/rg-globs.json")).unwrap())
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap().to_string())
        .collect()
}

/// `(globs, types, types_not)` from rg arguments.
fn split_args(args: &[String]) -> (Vec<String>, Vec<String>, Vec<String>) {
    let (mut g, mut t, mut tn) = (vec![], vec![], vec![]);
    for pair in args.chunks(2) {
        match pair[0].as_str() {
            "-g" => g.push(pair[1].clone()),
            "-t" => t.push(pair[1].clone()),
            "-T" => tn.push(pair[1].clone()),
            o => panic!("{o}"),
        }
    }
    (g, t, tn)
}

/// Every case as rg arguments with rg's answer.
fn cases() -> Vec<(Vec<String>, Vec<String>)> {
    let g = golden();
    let mut out = Vec::new();
    for c in g["cases"].as_array().unwrap() {
        let args = strs(&c["globs"])
            .into_iter()
            .flat_map(|x| ["-g".to_string(), x])
            .collect();
        out.push((args, strs(&c["files"])));
    }
    for c in g["type_cases"].as_array().unwrap() {
        out.push((strs(&c["args"]), strs(&c["files"])));
    }
    out
}

#[test]
fn the_filter_selects_exactly_what_rg_selects() {
    let paths = strs(&golden()["paths"]);
    let mut bad = Vec::new();
    for (args, want) in cases() {
        let (g, t, tn) = split_args(&args);
        let f = PathFilter::new(&g, &t, &tn).unwrap();
        let got: Vec<String> = paths.iter().filter(|p| f.keep(p)).cloned().collect();
        if got != want {
            bad.push(format!("{args:?}\n  rg:   {want:?}\n  lfrg: {got:?}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

fn server() -> &'static String {
    static S: OnceLock<String> = OnceLock::new();
    S.get_or_init(|| {
        let dir = tmp();
        let files: Files = golden()["paths"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| {
                let p: &'static str = Box::leak(p.as_str().unwrap().to_string().into_boxed_str());
                (p, b"needle\n".to_vec())
            })
            .collect();
        let m = make_corpus(
            dir.path(),
            &[("h/acme/globs", "main", vec![("main", files)])],
        );
        let snap = build_index(&m, &dir.path().join("idx"));
        let vis = visibility(
            serde_json::json!({"principals": {"alice": ["h/acme/*"], "bob": ["h/acme/*"]}}),
        );
        let url = serve(core(&snap, vis), Default::default());
        till_exit(dir);
        url
    })
}

fn listed(r: &Ran) -> Vec<String> {
    let mut v: Vec<String> = r
        .out()
        .lines()
        .map(|l| l.strip_prefix("h/acme/globs/").unwrap_or(l).to_string())
        .collect();
    v.sort();
    v
}

#[test]
fn end_to_end_files_and_searches_select_what_rg_selects() {
    let url = server();
    let mut bad = Vec::new();
    for (args, want) in cases() {
        let a: Vec<&str> = args.iter().map(String::as_str).collect();
        for mode in [&["--files"][..], &["-l", "needle"]] {
            let mut argv = a.clone();
            argv.extend_from_slice(mode);
            let r = lfrg(url, ALICE, false, &argv);
            let want_code = if want.is_empty() { 1 } else { 0 };
            let got = listed(&r);
            if got != want || r.code != want_code {
                bad.push(format!(
                    "{argv:?} (exit {}, {})\n  rg:   {want:?}\n  lfrg: {got:?}",
                    r.code,
                    r.err().trim_end()
                ));
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn positive_unions_are_sent_to_the_server_and_the_rest_is_not() {
    let url = server();
    let r = lfrg(
        url,
        ALICE,
        false,
        &["-l", "-g", "*.go", "-g", "*.md", "needle"],
    );
    let body = &r.requests[0].2;
    assert!(body.contains(r#""path":"{**/*.go,**/*.md}""#), "{body}");
    let r = lfrg(url, ALICE, false, &["-l", "-g", "!vendor", "needle"]);
    assert!(
        !r.requests[0].2.contains(r#""path""#),
        "{}",
        r.requests[0].2
    );
    let r = lfrg(url, ALICE, false, &["-l", "-t", "rust", "needle"]);
    assert!(
        r.requests[0].2.contains(r#""path":"{**/*.rs}""#),
        "{}",
        r.requests[0].2
    );
    // Positional paths take scope.path; globs are then client-side.
    let r = lfrg(
        url,
        ALICE,
        false,
        &["-l", "-g", "*.rs", "needle", "src", "./b/"],
    );
    assert!(
        r.requests[0].2.contains(r#""path":"{src,src/**,b,b/**}""#),
        "{}",
        r.requests[0].2
    );
    assert_eq!(
        listed(&r),
        ["b/src/w.rs", "src/lib.rs", "src/main.rs", "src/vendor/x.rs"]
    );
}

#[test]
fn unusable_globs_and_types_exit_2() {
    let url = server();
    for args in [
        &["-g", "a\\*b", "needle"][..],
        &["-g", "{a,b", "needle"],
        &["-t", "nosuchtype", "needle"],
        &["--iglob", "*.rs", "needle"],
        &["needle", "../x"],
        &["needle", "/etc"],
        &["needle", "src/*.rs"],
        &["--count-by-repo", "-g", "!vendor", "needle"],
    ] {
        let r = lfrg(url, ALICE, false, args);
        assert_eq!(r.code, 2, "{args:?}: {}", r.err());
        assert!(r.out.is_empty(), "{args:?}");
        assert!(
            r.requests.is_empty(),
            "{args:?}: refused before any request"
        );
    }
}
