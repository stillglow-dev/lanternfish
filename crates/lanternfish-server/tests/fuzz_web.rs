//! Seeded property tests for the web UI's parsers of attacker-controlled
//! input (`web::url`, the scoped search query, the highlighters).
//!
//! - **URL codec** (`decode_component`, `encode_component`,
//!   `decode_query`, `link`): total; decode inverts encode; the encoding
//!   uses only unreserved bytes and `%XX`.
//! - **Page parameters** (`SearchParams` with `ctx`, `FileParams`,
//!   `ReposParams`, `TreeParams`, `SymbolParams` with `sym`, `kind`, `repo`,
//!   `ref`, `in`): parse-print-parse is stable, and the printed URL is a
//!   fixed point.
//! - **`return_to` / `return_location`** (open-redirect surface): the
//!   result is always a same-site path on the allowlist (one leading `/`,
//!   no `//`, no backslash, no control character), `return_to` is
//!   idempotent, `return_location` adds at most `#L<n>`, and a canonical
//!   `/search` or `/symbol` URL within the cap comes back unchanged (so its
//!   `ctx`, `sym`, `kind`, `repo`, `ref` and `in` survive sign-in).
//! - **`parse_lines`, `PublicUrl::parse`, `b64url_decode`** (the last one
//!   reads the session cookie and the sign-in `state`): total, canonical,
//!   round-tripping.
//! - **Scope injection**: the page sends `scope_prefix(repo, dir) + q`.
//!   Whatever `q`, `repo` and `dir` are, a query that compiles never lets
//!   an occurrence outside `repo` (and outside `dir/`) pass its filters.
//! - **Highlighters** (`Lexer::line` over untrusted repository content,
//!   `Matcher::spans`, `quoted_backslash`): total, bounded time on long
//!   lines, spans sorted, disjoint, non-empty, in bounds and on character
//!   boundaries.
//!
//! `LANTERNFISH_FUZZ_CASES` / `LANTERNFISH_FUZZ_SEED` as in the other
//! `fuzz_*` tests (the properties run 1/4 to 1/50 of the case count).

#[path = "support/fuzz.rs"]
mod fuzz;

use std::time::{Duration, Instant};

use fuzz::{Rand, adversarial, input, mutate, run_div};
use lanternfish_server::search_code::{SearchCodeArgs, compile};
use lanternfish_server::web::lex::Lexer;
use lanternfish_server::web::search::{quoted_backslash, search_args, sent_query};
use lanternfish_server::web::spans::Matcher;
use lanternfish_server::web::url::{
    FileParams, MAX_RETURN_TO, PublicUrl, ReposParams, SearchParams, SymbolParams, TreeParams,
    b64url, b64url_decode, decode_component, decode_query, encode_component, link, parse_lines,
    return_location, return_to,
};
use rand::Rng;
use serde_json::json;

/// A value with URL-hostile bytes.
fn value(rng: &mut Rand) -> String {
    const EXTRA: &[&str] = &[
        "&",
        "=",
        "?",
        "#",
        "+",
        "%",
        "%2",
        "%zz",
        "%41",
        "%C3%A9",
        "%FF",
        "%00",
        " ",
        "/",
        "//",
        "\\",
        "\"",
        "'",
        "<",
        ">",
        "\u{e9}",
        "\u{1f600}",
        "\u{202e}",
        "\r\n",
        "javascript:",
        "https://evil.example",
        "@",
        ";",
    ];
    let mut s = match rng.random_range(0..3) {
        0 => input(rng),
        1 => String::new(),
        _ => String::from("x"),
    };
    for _ in 0..rng.random_range(0..4) {
        let at = (0..=s.len())
            .filter(|i| s.is_char_boundary(*i))
            .nth(rng.random_range(0..=s.chars().count()))
            .unwrap_or(s.len());
        s.insert_str(at, EXTRA[rng.random_range(0..EXTRA.len())]);
    }
    s
}

const NAMES: &[&str] = &[
    "q", "k", "refs", "lpf", "ctx", "repo", "dir", "ref", "path", "at", "lines", "from", "host",
    "after", "sym", "kind", "in", "x", "Q", "", "q ", "Sym", "ctx ",
];

fn pairs(rng: &mut Rand) -> Vec<(String, String)> {
    (0..rng.random_range(0..8))
        .map(|_| {
            (
                NAMES[rng.random_range(0..NAMES.len())].to_string(),
                value(rng),
            )
        })
        .collect()
}

/// A raw query string: encoded pairs, then mutated.
fn raw_query(rng: &mut Rand) -> String {
    let mut s = String::new();
    for (i, (k, v)) in pairs(rng).iter().enumerate() {
        if i > 0 {
            s.push('&');
        }
        s.push_str(k);
        s.push('=');
        if rng.random_range(0..3) == 0 {
            s.push_str(v);
        } else {
            s.push_str(&encode_component(v));
        }
    }
    if rng.random_range(0..3) == 0 {
        s = mutate(rng, &s);
    }
    s
}

fn query_of(url: &str) -> &str {
    url.split_once('?').map_or("", |(_, q)| q)
}

// ------------------------------------------------------------- codec

#[test]
fn codec_round_trips_and_is_total() {
    run_div("web_codec", 4, |rng, i| {
        let v = value(rng);
        let e = encode_component(&v);
        assert!(
            e.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~%+".contains(&b)),
            "case {i}: {e:?}"
        );
        assert_eq!(decode_component(&e).as_deref(), Ok(v.as_str()), "case {i}");
        // Any raw string: total, and an accepted one is valid UTF-8 by type.
        let raw = raw_query(rng);
        let _ = decode_component(&raw);
        let _ = decode_query(&raw);
        // link() round-trips through decode_query, in order, empties kept.
        let vals: Vec<String> = (0..rng.random_range(0..5)).map(|_| value(rng)).collect();
        let ps: Vec<(&'static str, &str)> = vals
            .iter()
            .enumerate()
            .map(|(k, v)| (["q", "repo", "x", "refs", "lines"][k % 5], v.as_str()))
            .collect();
        let url = link("/search", &ps);
        let back = decode_query(query_of(&url)).unwrap_or_else(|_| panic!("case {i}: {url:?}"));
        let want: Vec<(String, String)> = ps
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        assert_eq!(back, want, "case {i}: {url:?}");
    });
}

#[test]
fn page_parameters_parse_print_parse() {
    run_div("web_params", 4, |rng, i| {
        let raw = raw_query(rng);
        let Ok(ps) = decode_query(&raw) else {
            return;
        };
        macro_rules! check {
            ($t:ty) => {{
                let p = <$t>::from_pairs(&ps);
                let url = p.url();
                let back = decode_query(query_of(&url))
                    .unwrap_or_else(|_| panic!("case {i}: {url:?} from {raw:?}"));
                let p2 = <$t>::from_pairs(&back);
                assert_eq!(p2, p, "case {i}: {url:?} from {raw:?}");
                assert_eq!(p2.url(), url, "case {i}");
                assert!(
                    !url.contains('#') && !url.starts_with("//"),
                    "case {i}: {url:?}"
                );
            }};
        }
        check!(SearchParams);
        check!(FileParams);
        check!(ReposParams);
        check!(TreeParams);
        check!(SymbolParams);
    });
}

// ------------------------------------------------------- return_to

fn return_input(rng: &mut Rand) -> String {
    const PREFIX: &[&str] = &[
        "/search?",
        "/file?",
        "/repos?",
        "/tree?",
        "/symbol?",
        "/commits?",
        "/commit?",
        "/symbol/?",
        "/find?",
        "/explain?",
        "/find/?",
        "/EXPLAIN?",
        "/SYMBOL?",
        "/",
        "//evil.example/search?",
        "/\\evil.example",
        "https://evil.example/",
        "/search/../file?",
        "/%2f/evil?",
        "/search#",
        "",
        "/\t/evil",
        "/SEARCH?",
        "/search?/",
    ];
    let s = format!(
        "{}{}",
        PREFIX[rng.random_range(0..PREFIX.len())],
        raw_query(rng)
    );
    match rng.random_range(0..5) {
        0 => mutate(rng, &s),
        1 => adversarial(rng),
        _ => s,
    }
}

fn assert_same_site(r: &str, ctx: &str) {
    assert!(r.starts_with('/') && !r.starts_with("//"), "{ctx}: {r:?}");
    assert!(
        !r.contains('\\') && !r.chars().any(char::is_control),
        "{ctx}: {r:?}"
    );
    let path = r.split_once('?').map_or(r, |(p, _)| p);
    assert!(
        [
            "/", "/search", "/file", "/repos", "/tree", "/symbol", "/find", "/explain", "/commits",
            "/commit"
        ]
        .contains(&path),
        "{ctx}: {r:?}"
    );
}

#[test]
fn return_to_is_same_site_and_idempotent() {
    run_div("web_return_to", 4, |rng, i| {
        let s = return_input(rng);
        let ctx = format!("case {i}: {s:?}");
        let r = return_to(&s);
        assert_same_site(&r, &ctx);
        assert_eq!(return_to(&r), r, "{ctx}");
        let loc = return_location(&r);
        let tail = loc
            .strip_prefix(r.as_str())
            .unwrap_or_else(|| panic!("{ctx}: {loc:?}"));
        assert!(
            tail.is_empty()
                || tail
                    .strip_prefix("#L")
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())),
            "{ctx}: {loc:?}"
        );
    });
}

/// A canonical `/search` (with `ctx`) or `/symbol` URL within the cap is
/// stored by `return_to` unchanged: its parameters survive sign-in, and
/// nothing outside them does.
#[test]
fn search_ctx_and_symbol_return_urls_survive_sign_in() {
    let (mut sym_kept, mut ctx_kept) = (0, 0);
    run_div("web_return_symbol", 4, |rng, i| {
        let Ok(ps) = decode_query(&raw_query(rng)) else {
            return;
        };
        let mut p = SymbolParams::from_pairs(&ps);
        if rng.random_range(0..2) == 0 {
            p.sym = Some(value(rng)).filter(|v| !v.is_empty());
            p.kind = Some(["definitions", "references", "x"][rng.random_range(0..3)].into());
            p.scope = Some(["repo", "all", "y"][rng.random_range(0..3)].into());
        }
        let mut sp = SearchParams::from_pairs(&ps);
        if rng.random_range(0..2) == 0 {
            sp.ctx = Some(["0", "3", "10", "-1", "x"][rng.random_range(0..5)].into());
        }
        for (url, back) in [(p.url(), "sym"), (sp.url(), "ctx")] {
            let r = return_to(&url);
            let ctx = format!("case {i}: {url:?}");
            assert_same_site(&r, &ctx);
            if url.len() <= MAX_RETURN_TO && !url.chars().any(char::is_control) {
                assert_eq!(r, url, "{ctx}");
                if back == "sym" {
                    assert_eq!(
                        SymbolParams::from_pairs(&decode_query(query_of(&r)).unwrap()),
                        p,
                        "{ctx}"
                    );
                    sym_kept += usize::from(p.sym.is_some());
                } else {
                    let got = SearchParams::from_pairs(&decode_query(query_of(&r)).unwrap());
                    assert_eq!(got, sp, "{ctx}");
                    ctx_kept += usize::from(sp.ctx.is_some());
                }
            } else {
                assert!(r.len() <= MAX_RETURN_TO, "{ctx}");
            }
        }
    });
    assert!(
        sym_kept > 0 && ctx_kept > 0,
        "vacuous: {sym_kept} {ctx_kept}"
    );
}

#[test]
fn small_parsers_are_total_and_canonical() {
    run_div("web_small", 4, |rng, i| {
        // parse_lines
        let s = match rng.random_range(0..3) {
            0 => format!(
                "{}-{}",
                rng.random_range(0..30u64),
                rng.random_range(0..30u64)
            ),
            1 => value(rng),
            _ => {
                let n = rng.random_range(0..u64::MAX).to_string();
                mutate(rng, &n)
            }
        };
        if let Some((a, b)) = parse_lines(&s) {
            assert!(1 <= a && a <= b, "case {i}: {s:?}");
            let again = if a == b {
                a.to_string()
            } else {
                format!("{a}-{b}")
            };
            assert_eq!(parse_lines(&again), Some((a, b)), "case {i}");
        }
        // PublicUrl
        const HOSTS: &[&str] = &[
            "http://localhost",
            "http://127.0.0.1:8080",
            "http://[::1]:3000",
            "https://lf.example",
            "https://lf.example:8443/",
            "http://lf.example",
            "https://user@lf.example",
            "https://lf.example/path",
            "https://[::1",
            "https://lf.example:0",
            "https://lf.example:99999",
            "ftp://x",
            "http://127.0.0.1.evil.example",
            "http://localhost.evil.example",
        ];
        let u = match rng.random_range(0..3) {
            0 => HOSTS[rng.random_range(0..HOSTS.len())].to_string(),
            1 => {
                let h = HOSTS[rng.random_range(0..HOSTS.len())];
                mutate(rng, h)
            }
            _ => value(rng),
        };
        if let Ok(p) = PublicUrl::parse(&u) {
            let scheme = if p.secure() { "https" } else { "http" };
            assert_eq!(p.origin(), format!("{scheme}://{}", p.authority()), "{u:?}");
            assert!(
                !p.authority()
                    .chars()
                    .any(|c| "/?#@\\".contains(c) || c.is_whitespace() || c.is_control()),
                "case {i}: {u:?}"
            );
            assert!(p.port() != 0, "case {i}: {u:?}");
            if !p.secure() {
                let host = p
                    .authority()
                    .rsplit_once(':')
                    .map_or(p.authority(), |(h, port)| {
                        if port.bytes().all(|b| b.is_ascii_digit()) {
                            h
                        } else {
                            p.authority()
                        }
                    });
                let host = host.trim_start_matches('[').trim_end_matches(']');
                assert!(
                    host == "localhost"
                        || host
                            .parse::<std::net::IpAddr>()
                            .is_ok_and(|ip| ip.is_loopback()),
                    "case {i}: plain http on {u:?}"
                );
            }
            assert_eq!(PublicUrl::parse(p.origin()).as_ref(), Ok(&p), "case {i}");
        }
        // b64url
        let bytes: Vec<u8> = (0..rng.random_range(0..40)).map(|_| rng.random()).collect();
        let e = b64url(&bytes);
        assert_eq!(b64url_decode(&e), Some(bytes), "case {i}");
        let m = if rng.random_range(0..2) == 0 {
            mutate(rng, &e)
        } else {
            value(rng)
        };
        if let Some(b) = b64url_decode(&m) {
            assert_eq!(b64url(&b), m, "case {i}: non-canonical {m:?} accepted");
        }
    });
}

// --------------------------------------------------- scope injection

/// Fragments of a user-typed query, aimed at the prefix.
const QFRAGS: &[&str] = &[
    "foo",
    "bar",
    " ",
    "or",
    " or ",
    "(",
    ")",
    "\"",
    "\\",
    "-",
    "repo:",
    "r:",
    "file:",
    "f:",
    "lang:go",
    "case:no",
    "case:yes",
    "select:file",
    "select:repo",
    ".*",
    "x",
    "^",
    "$",
    "|",
    "(?i)",
    "(?s)",
    "content:",
    "regex:",
    "\u{e9}",
    "-repo:x",
    "-(",
    "or repo:.*",
    "\n",
];

fn user_query(rng: &mut Rand) -> String {
    let mut s = String::new();
    for _ in 0..rng.random_range(1..8) {
        s.push_str(QFRAGS[rng.random_range(0..QFRAGS.len())]);
    }
    s
}

fn scope_value(rng: &mut Rand) -> String {
    const IDS: &[&str] = &[
        "h/app", "h/x.y", "h/a b", "h/a\"b", "h/a\\b", "h/(a)", "h/a|b", "h/a.*", "h/\u{e9}",
        "H/App", "h/a)", "h/a$", "h/^a", "h/[a]",
    ];
    match rng.random_range(0..3) {
        0 => IDS[rng.random_range(0..IDS.len())].to_string(),
        1 => {
            let id = IDS[rng.random_range(0..IDS.len())];
            mutate(rng, id)
        }
        _ => input(rng),
    }
}

/// Repos and paths that must not pass a scope on `repo` and `dir`.
fn probes(repo: &str, dir: &str) -> Vec<(String, String)> {
    let mut repos = vec![
        format!("{repo}x"),
        format!("x{repo}"),
        repo.to_uppercase(),
        repo.to_lowercase(),
        format!("{repo}/"),
        "h/other".to_string(),
        String::new(),
    ];
    if let Some(c) = repo.chars().next() {
        repos.push(repo[c.len_utf8()..].to_string());
    }
    repos.retain(|r| r != repo);
    let mut out: Vec<(String, String)> =
        repos.into_iter().map(|r| (r, format!("{dir}/f"))).collect();
    if !dir.is_empty() {
        for p in [
            format!("{dir}x/f"),
            format!("x/{dir}/f"),
            dir.to_string(),
            format!("{}/f", dir.to_uppercase()),
            "f".to_string(),
        ] {
            if !p.starts_with(&format!("{dir}/")) {
                out.push((repo.to_string(), p));
            }
        }
    }
    out
}

#[test]
fn a_scoped_search_never_leaves_its_scope() {
    let mut compiled = 0usize;
    let mut total = 0usize;
    run_div("web_scope", 10, |rng, i| {
        let repo = scope_value(rng);
        let dir = if rng.random_range(0..2) == 0 {
            String::new()
        } else {
            scope_value(rng)
        };
        if repo.is_empty() {
            return;
        }
        let p = SearchParams {
            q: Some(user_query(rng)),
            repo: Some(repo.clone()),
            dir: (!dir.is_empty()).then(|| dir.clone()),
            ..Default::default()
        };
        total += 1;
        let sent = sent_query(&p).unwrap();
        let Some(args) = search_args(&p) else {
            panic!("case {i}: no args for {p:?}");
        };
        assert_eq!(args["query"], json!(sent));
        let Ok(a) = serde_json::from_value::<SearchCodeArgs>(args) else {
            return;
        };
        let Ok(c) = compile(&a) else {
            return;
        };
        compiled += 1;
        let prog = &c.program;
        for (r, path) in probes(&repo, &dir) {
            assert!(
                !prog.occ_passes(&r, &path),
                "case {i}: scope {repo:?} {dir:?} with q {:?} lets {r:?} {path:?} pass",
                p.q
            );
        }
    });
    assert!(compiled * 20 >= total, "vacuous: {compiled}/{total}");
}

// ------------------------------------------------------- highlighters

const LEX_PATHS: &[&str] = &[
    "a.c",
    "a.cs",
    "a.cpp",
    "a.css",
    "Dockerfile",
    "a.go",
    "a.html",
    "a.java",
    "a.js",
    "a.json",
    "a.kt",
    "Makefile",
    "a.php",
    "a.proto",
    "a.py",
    "a.rb",
    "a.rs",
    "a.scala",
    "a.sh",
    "a.sql",
    "a.swift",
    "a.toml",
    "a.ts",
    "a.xml",
    "a.yaml",
    "a.md",
    "a.txt",
];

const CODE: &[&str] = &[
    "/*",
    "*/",
    "//",
    "#",
    "--",
    "\"",
    "'",
    "`",
    "\\",
    "\"\"\"",
    "'''",
    "r#\"",
    "\"#",
    "<!--",
    "-->",
    "${",
    "}",
    "{",
    "x",
    "fn",
    "if",
    "let",
    "0x1F",
    "1e10",
    "1.",
    " ",
    "\t",
    "\u{e9}",
    "\u{1f600}",
    "\u{202e}",
    "\r",
    "\0",
    "<<EOF",
    "EOF",
    "[[",
    "]]",
    "=begin",
    "=end",
    "@\"",
    "$\"",
    "{{",
    "%>",
    "<?php",
    "?>",
];

fn code_line(rng: &mut Rand) -> String {
    let mut s = String::new();
    let n = if rng.random_range(0..50) == 0 {
        20_000
    } else {
        rng.random_range(0..20)
    };
    for _ in 0..n {
        s.push_str(CODE[rng.random_range(0..CODE.len())]);
    }
    s
}

fn check_spans(line: &str, spans: &[(usize, usize)], ctx: &str) {
    let mut at = 0;
    for &(a, b) in spans {
        assert!(
            a >= at && a < b && b <= line.len(),
            "{ctx}: {spans:?} on {line:?}"
        );
        assert!(
            line.is_char_boundary(a) && line.is_char_boundary(b),
            "{ctx}: {spans:?}"
        );
        at = b;
    }
}

#[test]
fn lexer_spans_are_well_formed_and_fast() {
    run_div("web_lex", 50, |rng, i| {
        let path = LEX_PATHS[rng.random_range(0..LEX_PATHS.len())];
        let Some(mut lx) = Lexer::for_path(path) else {
            return;
        };
        for k in 0..rng.random_range(1..12) {
            let line = code_line(rng);
            let t = Instant::now();
            let spans = lx.line(&line);
            let el = t.elapsed();
            assert!(
                el < Duration::from_secs(2),
                "case {i}: {path} line {k} ({} bytes) took {el:?}",
                line.len()
            );
            let plain: Vec<(usize, usize)> = spans.iter().map(|(a, b, _)| (*a, *b)).collect();
            check_spans(&line, &plain, &format!("case {i}: {path} line {k}"));
        }
    });
}

#[test]
fn match_spans_are_well_formed_and_quoted_backslash_is_total() {
    run_div("web_spans", 20, |rng, i| {
        let q = user_query(rng);
        let _ = quoted_backslash(&q);
        let _ = quoted_backslash(&adversarial(rng));
        let args = if rng.random_range(0..2) == 0 {
            json!({"query": q, "syntax": "zoekt"})
        } else {
            json!({"query": input(rng), "regex": rng.random_range(0..2) == 0})
        };
        let Some(m) = Matcher::for_search(&args) else {
            return;
        };
        for _ in 0..4 {
            let line = if rng.random_range(0..2) == 0 {
                code_line(rng)
            } else {
                format!("{} foo bar \u{e9}x {}", value(rng), user_query(rng))
            };
            let t = Instant::now();
            let s = m.spans(&line);
            assert!(t.elapsed() < Duration::from_secs(2), "case {i}: {args}");
            check_spans(&line, &s, &format!("case {i}: {args}"));
        }
    });
}
