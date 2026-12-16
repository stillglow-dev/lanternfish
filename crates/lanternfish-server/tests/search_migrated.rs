//! Terms of a query written for another product (backlog R31, and L4 of
//! R6's review), against a corpus that holds the very text: the unquoted
//! term is refused, and the rewrite its hint gives finds the lines.
//!
//! The shared fixtures hold none of these strings, so a "still a text
//! search" check over them compares an empty answer with an empty answer.
//! This corpus has one file whose lines are the texts in question:
//!
//! - a term that is refused (`author:alice`, `m:oMath`, `Rev:main`, and
//!   since backlog R40 `Author:alice`, `Type:diff`, `R:x`) is refused by
//!   `search_code`, `explain_query` and `/api/search` with the same hint,
//!   and the hint's rewrite, run as it is given, returns exactly the lines
//!   that contain the text;
//! - a term that is text without quotes (`message::Kind`, `message:` in
//!   `message: String`, `File::open`, `Author::new`, `Type: Foo`, `R:/x`,
//!   `C:/Windows`) finds its lines;
//! - (backlog R60) a second corpus of terms with regex metacharacters
//!   (`after:content-['']`, `author:f(x)`, `before:a.b`, `m:[x`,
//!   `message:a\.b`, whose `\` gets a second reading) and their
//!   decoys: the rewrite, sent back through `search_code` with `regex`
//!   true and false, the web UI's search arguments and `/api/search`,
//!   finds exactly the lines with the text, and a negated term's rewrite
//!   drops the file that holds them (a NOT applies to a whole file) and
//!   keeps the decoy file.

#[path = "support/fixture_dir.rs"]
mod fixture_dirs;

#[path = "support/corpus.rs"]
mod corpus;

use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};

use corpus::{build_index, make_corpus};
use lanternfish_server::admission::CancelToken;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::visibility::AllVisible;
use lanternfish_server::zoekt_api;
use serde_json::{Value, json};

const PATH: &str = "src/notes.txt";

/// The file, one text per line (line numbers from 1).
const LINES: &[&str] = &[
    "// author:alice wrote this",
    "use message::Kind;",
    "    message: String,",
    "<div class=\"before:absolute after:content-none\">",
    "<m:oMath><m:r>x</m:r></m:oMath>",
    "m := 1; m:=make(map[string]int)",
    "Rev:main Repo:x FILE:y",
    "type:diff context:global",
    "let f = File::open(path)?;",
    "Author:alice R:x",
    "committer:bob until:now since:then msg:fix",
    "nothing to see here",
    // Backlog R40.
    "Type:diff Context:x Branch:main PatternType:regexp",
    "L:go T:commit -Message:x",
    "Author::new Type: Foo C:/Windows B:255 T:Clone R:/x",
];

struct Fx {
    snap: Arc<dyn IndexSnapshot>,
    _dir: tempfile::TempDir,
}

fn core() -> Core {
    static F: OnceLock<Fx> = OnceLock::new();
    core_of(&F, "migrated", LINES)
}

/// A core over one file, `PATH` in `h/app`, whose lines are `lines`.
fn core_of(cell: &'static OnceLock<Fx>, name: &str, lines: &[&str]) -> Core {
    core_of_files(cell, name, &[(PATH, lines)])
}

/// A core over files of `h/app`, each with its lines.
fn core_of_files(
    cell: &'static OnceLock<Fx>,
    name: &str,
    files: &[(&'static str, &[&str])],
) -> Core {
    let f = cell.get_or_init(|| {
        let dir = fixture_dirs::static_tempdir();
        let m = make_corpus(
            &dir.path().join("mirrors"),
            name,
            vec![(
                "h/app",
                "main",
                vec![(
                    "main",
                    files
                        .iter()
                        .map(|(path, lines)| (*path, format!("{}\n", lines.join("\n"))))
                        .collect(),
                )],
            )],
        );
        Fx {
            snap: build_index(&m, &dir.path().join("idx")),
            _dir: dir,
        }
    });
    let clock = Arc::new(ManualClock::fixed());
    Core::with_config(
        Arc::new(StaticSource::new(f.snap.clone())),
        Arc::new(AllVisible::new(clock.now())),
        clock,
        CoreConfig::default(),
    )
}

/// The lines (from 1) that contain any of `texts`, as written.
fn lines_with(texts: &[&str]) -> BTreeSet<u64> {
    LINES
        .iter()
        .enumerate()
        .filter(|(_, l)| texts.iter().any(|t| l.contains(t)))
        .map(|(i, _)| i as u64 + 1)
        .collect()
}

fn tool(core: &Core, name: &str, args: &Value) -> Result<Value, Value> {
    tools::call(
        core,
        &Principal::user("alice"),
        name,
        args,
        CancelToken::new(),
    )
    .map(|o| o.structured)
    .map_err(|e| e.to_json())
}

/// The matching lines `search_code` returns for a zoekt-syntax query.
fn search_lines(core: &Core, q: &str) -> BTreeSet<u64> {
    lines_of(
        core,
        json!({"query": q, "syntax": "zoekt", "case_sensitive": true, "k": null,
                "lines_per_file": 100}),
    )
}

/// The matching lines of a `search_code` call with these arguments.
fn lines_of(core: &Core, args: Value) -> BTreeSet<u64> {
    let q = &args["query"];
    let v = tool(core, "search_code", &args).unwrap_or_else(|e| panic!("{q:?}: {e}"));
    assert_eq!(v["complete"], json!(true), "{q:?}: {v}");
    let mut out = BTreeSet::new();
    for row in v["results"].as_array().unwrap() {
        assert_eq!(row["repo"], json!("h/app"), "{q:?}");
        assert_eq!(row["path"], json!(PATH), "{q:?}");
        for l in row["lines"].as_array().unwrap() {
            out.insert(l[0].as_u64().unwrap());
        }
    }
    out
}

fn api(core: &Core, q: &str) -> (u16, Value) {
    let r = zoekt_api::api_search(
        core,
        &Principal::user("alice"),
        json!({ "Q": q }).to_string().as_bytes(),
        CancelToken::new(),
    );
    (r.status, serde_json::from_slice(&r.body).unwrap())
}

/// The matching lines `/api/search` returns.
fn api_lines(core: &Core, q: &str) -> BTreeSet<u64> {
    let (status, v) = api(core, &format!("case:yes {q}"));
    assert_eq!(status, 200, "{q:?}: {v}");
    let mut out = BTreeSet::new();
    for f in v["Result"]["Files"].as_array().unwrap() {
        assert_eq!(f["FileName"], json!(PATH), "{q:?}");
        for l in f["LineMatches"].as_array().unwrap() {
            out.insert(l["LineNumber"].as_u64().unwrap());
        }
    }
    out
}

/// The rewrite a refusal's hint leads with.
fn rewrite_in(hint: &str) -> &str {
    hint.strip_prefix("to search for this text, write `")
        .and_then(|r| r.split_once("`; "))
        .map(|(r, _)| r)
        .unwrap_or_else(|| panic!("no rewrite in {hint:?}"))
}

/// A refused term, and the same term in the rewrite its hint gives: the
/// refusal is the same from `search_code`, `explain_query` and
/// `/api/search`, and the rewrite finds exactly the lines with the text.
#[test]
fn the_hints_rewrite_finds_the_lines_the_term_is_in() {
    let core = core();
    // (the term as a migrated query has it, the text it is)
    let cases: &[(&str, &str)] = &[
        ("author:alice", "author:alice"),
        ("committer:bob", "committer:bob"),
        ("until:now", "until:now"),
        ("since:then", "since:then"),
        ("msg:fix", "msg:fix"),
        ("message:\" String\"", "message: String"),
        ("before:absolute", "before:absolute"),
        ("after:content-none", "after:content-none"),
        ("m:oMath", "m:oMath"),
        ("m:=make", "m:=make"),
        ("m:r", "m:r"),
        ("type:diff", "type:diff"),
        ("context:global", "context:global"),
        ("Rev:main", "Rev:main"),
        ("Repo:x", "Repo:x"),
        ("FILE:y", "FILE:y"),
        // Backlog R40 (D74): a reserved name in another case, and the
        // two one-letter names refused by their value.
        ("Author:alice", "Author:alice"),
        ("Type:diff", "Type:diff"),
        ("Context:x", "Context:x"),
        ("Branch:main", "Branch:main"),
        ("PatternType:regexp", "PatternType:regexp"),
        ("Message:x", "Message:x"),
        ("L:go", "L:go"),
        ("T:commit", "T:commit"),
        ("R:x", "R:x"),
        ("B:255", "B:255"),
        ("T:Clone", "T:Clone"),
    ];
    for (term, text) in cases {
        let want = lines_with(&[text]);
        assert!(!want.is_empty(), "{term}: the corpus has the text");
        for q in [
            term.to_string(),
            format!("{term} e"),
            format!("e -{term}"),
            format!("(e or {term})"),
        ] {
            // Refused, the same from all three, with one hint.
            let args = json!({"query": q, "syntax": "zoekt"});
            let e = tool(&core, "search_code", &args).expect_err(&q);
            assert_eq!(e["error"]["code"], json!("unsupported_query"), "{q:?}");
            assert_eq!(
                tool(&core, "explain_query", &args).expect_err(&q),
                e,
                "{q:?}: explain_query gives another refusal"
            );
            let hint = e["error"]["hint"].as_str().unwrap();
            let (status, v) = api(&core, &q);
            assert_eq!(status, 400, "{q:?}: {v}");
            assert_eq!(
                v["Error"],
                json!(format!(
                    "unsupported_query: {} ({hint})",
                    e["error"]["detail"].as_str().unwrap()
                )),
                "{q:?}"
            );
            // The rewrite, as given; a negated term's keeps its `-`
            // (backlog R60).
            let rewrite = rewrite_in(hint);
            // A NOT applies to a whole file, and this file holds the
            // text, so beside `e` it excludes the file.
            if let Some(positive) = rewrite.strip_prefix('-') {
                assert!(q.starts_with("e -"), "{q:?}: {rewrite}");
                let both = format!("e {rewrite}");
                assert_eq!(search_lines(&core, &both), BTreeSet::new(), "{q:?}: {both}");
                assert_eq!(api_lines(&core, &both), BTreeSet::new(), "{q:?}: {both}");
                assert_eq!(search_lines(&core, positive), want, "{q:?}: {positive}");
                continue;
            }
            assert_eq!(search_lines(&core, rewrite), want, "{q:?}: {rewrite}");
            assert_eq!(api_lines(&core, rewrite), want, "{q:?}: {rewrite}");
            // And in the term's place in the query (for the forms where
            // the other word, `e`, does not add or take lines).
            if q == *term {
                let ex = tool(
                    &core,
                    "explain_query",
                    &json!({"query": rewrite, "syntax": "zoekt"}),
                )
                .unwrap();
                let atoms = ex["results"]["atoms"].as_array().unwrap();
                assert_eq!(atoms.len(), 1, "{q:?}");
                // Quoted terms are regexes here (the default): the
                // pattern is the text with its metacharacters escaped.
                assert_eq!(atoms[0]["pattern"], json!(regex::escape(text)), "{q:?}");
            }
        }
    }
}

/// What is text without quotes finds its lines: an R31 name with a second
/// colon or with no value, a field name with a second colon, a reserved
/// name in another case with a second colon or with no value, and an
/// upper-case one-letter name that is not refused (backlog R40).
#[test]
fn text_that_only_looks_like_a_field_is_found() {
    let core = core();
    // (the query, the texts whose lines it returns)
    let cases: &[(&str, &[&str])] = &[
        ("message::Kind", &["message::Kind"]),
        ("message: String", &["message:", "String"]),
        ("(String or message:)", &["message:", "String"]),
        ("File::open", &["File::open"]),
        ("Author::new", &["Author::new"]),
        ("Type: Foo", &["Type:", "Foo"]),
        ("(Foo or Type:)", &["Type:", "Foo"]),
        ("R:/x", &["R:/x"]),
        ("C:/Windows", &["C:/Windows"]),
        ("\"Author:alice\"", &["Author:alice"]),
        ("\"author:alice\"", &["author:alice"]),
        ("content:\"type:diff\"", &["type:diff"]),
    ];
    for (q, texts) in cases {
        let want = lines_with(texts);
        assert!(!want.is_empty(), "{q}");
        assert_eq!(search_lines(&core, q), want, "{q:?}");
        assert_eq!(api_lines(&core, q), want, "{q:?}");
    }
    // The control: the same file, a text it does not have.
    assert_eq!(search_lines(&core, "\"author:bob\""), BTreeSet::new());
}

/// Backlog R60 (H1): the second corpus, two files. Every line holds
/// `row`, so that a negated term has a positive one beside it. The text
/// file holds each refused term's literal text; the decoy file holds none
/// of them, only lines that the text, read as a regex, would also match.
/// A NOT excludes a whole file (content atoms are evaluated per file), so
/// a negated rewrite must keep the decoy file and drop the text file.
const R60_TEXT: &str = "src/text.txt";
const R60_TEXT_LINES: &[&str] = &[
    "row <b class=\"after:content-['']\">",
    "row author:f(x) call",
    "row before:a.b dotted",
    "row m:[x bracket",
    "row author:(a open",
    "row author:x) close",
    "row author:x plain",
    "row nothing",
    "row message:a.b dot",
    r"row message:a\.b backslash",
    // Backlog R40: a reserved name in another case.
    "row Author:g(y) capitalised",
    "row <b class=\"After:border-['']\"> capitalised",
    "row R:f(x) one letter",
];
const R60_DECOY: &str = "src/decoy.txt";
const R60_DECOY_LINES: &[&str] = &[
    "row after:content-' decoy",
    "row author:fx decoy",
    "row before:aXb decoy",
    "row m:x decoy",
    "row author:a decoy",
    "row content-[x] decoy",
    "row message:aXb decoy",
    "row Author:gy decoy",
    "row After:border-' decoy",
    "row R:fx decoy",
];

fn r60_core() -> Core {
    static F: OnceLock<Fx> = OnceLock::new();
    core_of_files(
        &F,
        "rewrite-hint",
        &[(R60_TEXT, R60_TEXT_LINES), (R60_DECOY, R60_DECOY_LINES)],
    )
}

/// `(path, line)` of every line of `file` (from 1) that holds `text`, or
/// every line with `text` empty.
fn r60_lines(file: &str, text: &str) -> BTreeSet<(String, u64)> {
    let lines = if file == R60_TEXT {
        R60_TEXT_LINES
    } else {
        R60_DECOY_LINES
    };
    lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.contains(text))
        .map(|(i, _)| (file.to_string(), i as u64 + 1))
        .collect()
}

/// One way a query reaches the parser: the arguments it sends for a query
/// string. The web UI's search page sends what `search_args` builds.
#[derive(Debug, Clone, Copy)]
enum Via {
    /// `search_code` with `regex: true`.
    ToolRegex,
    /// `search_code` with `regex: false`.
    ToolLiteral,
    /// The web UI's search page: `search_code` with the page's arguments
    /// (no `regex`, so the tool's default, `true`).
    Web,
    /// `/api/search` (regex always).
    Api,
}

fn args_via(via: Via, q: &str) -> Value {
    match via {
        Via::ToolRegex | Via::Api => json!({"query": q, "syntax": "zoekt", "regex": true,
                                 "case_sensitive": true, "k": null, "lines_per_file": 100}),
        Via::ToolLiteral => json!({"query": q, "syntax": "zoekt", "regex": false,
                                   "case_sensitive": true, "k": null, "lines_per_file": 100}),
        Via::Web => {
            use lanternfish_server::web::search::search_args;
            use lanternfish_server::web::url::SearchParams;
            let p = SearchParams::from_pairs(&[("q".to_string(), q.to_string())]);
            let mut a = search_args(&p).unwrap();
            // The page parses as search_code does by default: regex on.
            assert_eq!(a["syntax"], json!("zoekt"), "{a}");
            assert!(a.get("regex").is_none(), "{a}");
            a["k"] = json!(null);
            a["lines_per_file"] = json!(100);
            a
        }
    }
}

/// The hint of the refusal of `q` by this path.
fn hint_via(core: &Core, via: Via, q: &str) -> String {
    if let Via::Api = via {
        // "code: detail (hint)"; the detail holds no " (".
        let (status, v) = api(core, q);
        assert_eq!(status, 400, "{q:?}: {v}");
        let s = v["Error"].as_str().unwrap();
        let s = s.strip_prefix("unsupported_query: ").unwrap();
        let open = s.find(" (").unwrap();
        return s[open + 2..s.len() - 1].to_string();
    }
    let e = tool(core, "search_code", &args_via(via, q)).expect_err(q);
    assert_eq!(e["error"]["code"], json!("unsupported_query"), "{q:?}");
    e["error"]["hint"].as_str().unwrap().to_string()
}

/// `(path, line)` of the matching lines by this path.
fn lines_via(core: &Core, via: Via, q: &str) -> BTreeSet<(String, u64)> {
    let mut out = BTreeSet::new();
    if let Via::Api = via {
        let q = format!("case:yes {q}");
        let (status, v) = api(core, &q);
        assert_eq!(status, 200, "{q:?}: {v}");
        for f in v["Result"]["Files"].as_array().unwrap() {
            let path = f["FileName"].as_str().unwrap();
            for l in f["LineMatches"].as_array().unwrap() {
                out.insert((path.to_string(), l["LineNumber"].as_u64().unwrap()));
            }
        }
        return out;
    }
    let v = tool(core, "search_code", &args_via(via, q)).unwrap_or_else(|e| panic!("{q:?}: {e}"));
    assert_eq!(v["complete"], json!(true), "{q:?}: {v}");
    for row in v["results"].as_array().unwrap() {
        let path = row["path"].as_str().unwrap();
        for l in row["lines"].as_array().unwrap() {
            out.insert((path.to_string(), l[0].as_u64().unwrap()));
        }
    }
    out
}

/// H1 of R60: the rewrite a refusal suggests, sent back through the same
/// path in the same mode, finds exactly the lines that hold the term's
/// text, and no decoy. In regex mode it is the term with its
/// metacharacters escaped; quoted as it was, `before:a.b` matched
/// `before:aXb`, `author:f(x)` matched `author:fx` only, and `m:[x` was an
/// invalid regex. A negated term's rewrite keeps its `-` (L2): beside
/// `row` it drops the text file and keeps the decoy file whole.
#[test]
fn the_rewrite_finds_exactly_the_terms_text_in_every_mode() {
    let core = r60_core();
    let terms = [
        "after:content-['']",
        "author:f(x)",
        "before:a.b",
        "m:[x",
        "author:(a",
        "author:x)",
        "author:x",
        r"message:a\.b",
        // Backlog R40 (D74): refused in another case too, with the same
        // rewrite rule.
        "Author:g(y)",
        "After:border-['']",
        // And a one-letter alias in upper case.
        "R:f(x)",
    ];
    let decoy_file = r60_lines(R60_DECOY, "");
    for term in terms {
        let want = r60_lines(R60_TEXT, term);
        assert!(!want.is_empty(), "{term}: the text file has the text");
        assert!(
            r60_lines(R60_DECOY, term).is_empty(),
            "{term}: the decoy file has no text"
        );
        for via in [Via::ToolRegex, Via::ToolLiteral, Via::Web, Via::Api] {
            let h = hint_via(&core, via, term);
            let rewrite = rewrite_in(&h).to_string();
            assert!(!rewrite.starts_with('-'), "{term} {via:?}: {rewrite}");
            assert_eq!(
                lines_via(&core, via, &rewrite),
                want,
                "{term} {via:?}: {rewrite}"
            );
            // M1 of R60's read: where quoted terms are regexes, a term
            // with a `\` also gets the reading of the `\` as a regex
            // escape, which finds `message:a.b` and only it.
            let second = h
                .split_once("; if a backslash in it was a regex escape, write `")
                .and_then(|(_, r)| r.split_once('`'))
                .map(|(r, _)| r.to_string());
            match (term.contains('\\'), via) {
                (true, Via::ToolRegex | Via::Web | Via::Api) => {
                    let second = second.unwrap_or_else(|| panic!("{term} {via:?}: {h}"));
                    assert_eq!(
                        lines_via(&core, via, &second),
                        r60_lines(R60_TEXT, "message:a.b"),
                        "{term} {via:?}: {second}"
                    );
                }
                _ => assert_eq!(second, None, "{term} {via:?}: {h}"),
            }
            let q = format!("row -{term}");
            let h = hint_via(&core, via, &q);
            let neg = rewrite_in(&h);
            assert_eq!(neg, format!("-{rewrite}"), "{q:?} {via:?}");
            assert_eq!(
                lines_via(&core, via, &format!("row {neg}")),
                decoy_file,
                "{q:?} {via:?}: {neg}"
            );
        }
    }
    // The meaning of quoting is unchanged: a quoted term is still a regex
    // where the mode says so, so the pre-R60 rewrite over-matches there
    // and is exact in literal mode.
    let at = |f: &str, n: u64| (f.to_string(), n);
    let quoted = "\"before:a.b\"";
    let both: BTreeSet<_> = [at(R60_TEXT, 3), at(R60_DECOY, 3)].into_iter().collect();
    assert_eq!(lines_via(&core, Via::ToolRegex, quoted), both);
    assert_eq!(lines_via(&core, Via::Web, quoted), both);
    assert_eq!(lines_via(&core, Via::Api, quoted), both);
    assert_eq!(
        lines_via(&core, Via::ToolLiteral, quoted),
        [at(R60_TEXT, 3)].into_iter().collect(),
    );
    assert_eq!(
        lines_via(&core, Via::ToolRegex, "\"author:f(x)\""),
        [at(R60_DECOY, 2)].into_iter().collect(),
    );
}
