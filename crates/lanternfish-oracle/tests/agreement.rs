//! Oracle agreement on the fixtures: rg (A) and grep -P / -F (B) agree
//! exactly on every query of a 60-query set spanning C1–C10, and both match a
//! brute-force `regex::bytes` reference. Also exercises `compare` end to end.

mod common;

use std::collections::BTreeSet;

use common::{Reference, query, run};
use lanternfish_core::{Engine, QueryClass, SearchOpts, fixtures};
use lanternfish_oracle::{GrepOracle, RgOracle, Status, compare};

use QueryClass::*;

/// (class, pattern, is_regex, case_sensitive, repo filter)
type Spec = (
    QueryClass,
    &'static str,
    bool,
    bool,
    Option<&'static [&'static str]>,
);

const VENDORER: &[&str] = &["fixtures/vendorer"];
const FORK: &[&str] = &["fixtures/alpha-fork"];
const ALPHA_EDGE: &[&str] = &["fixtures/alpha", "fixtures/edge"];
const NONE: &[&str] = &[];

const QUERIES: &[Spec] = &[
    // C1 rare identifiers
    (C1, "NEEDLE_IN_LONG_LINE", false, true, None),
    (C1, "LATE_NUL_MARKER", false, true, None),
    (C1, "EXACT_MIB_MARKER", false, true, None),
    (C1, "NO_EOL_MARKER", false, true, None),
    (C1, "featureXHandler", false, true, None),
    (
        C1,
        "THNN_CudaSpatialConvolution_updateOutput",
        false,
        true,
        None,
    ),
    (C1, "SPACE_PATH_MARKER", false, true, None),
    (C1, "EXEC_MARKER", false, true, None),
    // C2 medium literals
    (C2, "context.WithValue", false, true, None),
    (C2, "func ", false, true, None),
    (C2, "return", false, true, None),
    (C2, "HttpClient", false, true, None),
    // C3 common / short
    (C3, "err", false, true, None),
    (C3, "e", false, true, None),
    (C3, "n", false, true, None),
    (C3, "::", false, true, None),
    // C4 punctuation snippets
    (C4, "if err != nil {", false, true, None),
    (C4, "::new(", false, true, None),
    (C4, "y!= nil {", false, true, None),
    (C4, "Vec::new()", false, true, None),
    (C4, "\treturn", false, true, None),
    (C4, "(1);", false, true, None),
    (C4, "\\", false, true, None),
    // C5 case-insensitive literals (ASCII-only folding)
    (C5, "kelvin", false, false, None),
    (C5, "stop", false, false, None),
    (C5, "httpclient", false, false, None),
    (C5, "crlf_marker", false, false, None),
    (C5, "café", false, false, None),
    (C5, "\u{17F}top", false, false, None),
    (C5, "abc123", false, false, None),
    // C6 anchored regexes
    (C6, r"^func [A-Za-z0-9_]+Handler\(", true, true, None),
    (C6, r"CRLF_MARKER end\r$", true, true, None),
    (C6, r"CRLF_MARKER end$", true, true, None),
    (C6, r"\{.$", true, true, None),
    (C6, r"^\s+return", true, true, None),
    (C6, r"^}$", true, true, None),
    (C6, r"MARKER$", true, true, None),
    (C6, r"\Aversion", true, true, None),
    (C6, r"nil \{\z", true, true, None),
    // C7 no usable literal
    (C7, r"[A-Z]{3}[0-9]+", true, true, None),
    (C7, r"\d+\.\d+", true, true, None),
    (C7, r"[[:upper:]]{4,}_[[:upper:]]+", true, true, None),
    (C7, r"\b\w{20,}\b", true, true, None),
    (C7, r"[^\x00-\x7F]+", true, true, None),
    (C7, r"n\x00L", true, true, None),
    (C7, r"\s{2,}", true, true, None),
    (C7, r"[^a-z ]{30,}", true, true, None),
    (C7, r"n.{300}", true, true, None),
    (C7, r"[^a]top", true, false, None),
    (C7, r"\W\w+\(\d\)", true, true, None),
    (C7, r"[[:punct:]]{3}", true, true, None),
    // C8 zero-hit
    (C8, "TOO_LARGE_MARKER", false, true, None),
    (C8, "BINARY_MARKER", false, true, None),
    (C8, "SYMLINK_TARGET_MARKER", false, true, None),
    (C8, "NON_UTF8_PATH_MARKER", false, true, None),
    (C8, "git-lfs", false, true, None),
    (C8, "CAFÉ", false, false, None),
    (C8, r"zzz[0-9]qqq", true, true, None),
    // C9 alternations
    (C9, r"fooClient|FooClient|foo_client", true, true, None),
    (C9, r"(?:Http|HTTP)Client", true, true, None),
    (
        C9,
        r"WithValue|healthHandler|featureXHandler",
        true,
        true,
        None,
    ),
    (C9, r"kelvin|stop", true, false, None),
    (C9, r"(é|ſ)+", true, true, None),
    (C9, r"(?P<x>err|nil)\s*\{", true, true, None),
    // C10 filtered
    (C10, "HttpClient", false, true, Some(VENDORER)),
    (C10, "nil", false, true, Some(NONE)),
    (C10, "main", false, true, Some(ALPHA_EDGE)),
    (C10, r"Foo::new\(", true, true, Some(FORK)),
    (C10, r"retr(y|ies)", true, false, Some(FORK)),
];

#[test]
fn rg_and_grep_agree_on_the_fixture_query_set() {
    let data = tempfile::tempdir().unwrap();
    let m = fixtures::build(&data.path().join("fixtures")).unwrap();
    let dir = data.path().join("index");
    std::fs::create_dir_all(&dir).unwrap();
    let mut rg = RgOracle::legacy_d2();
    rg.index(&m, &dir).unwrap();
    let mut grep = GrepOracle::legacy_d2();
    grep.open(&m, &dir).unwrap();
    let reference = Reference::new(&m);

    assert!(QUERIES.len() >= 40, "{} queries", QUERIES.len());
    let classes: BTreeSet<_> = QUERIES.iter().map(|s| s.0).collect();
    assert_eq!(
        classes.len(),
        QueryClass::ACTIVE.len(),
        "every active class"
    );

    let mut nonzero = 0;
    let mut failures = Vec::new();
    for (i, &(class, pattern, is_regex, cs, repos)) in QUERIES.iter().enumerate() {
        let q = query(
            &format!("{class}-oracle-{i:03}"),
            class,
            pattern,
            is_regex,
            cs,
            repos,
        );
        let a = run(&rg, &q);
        let b = run(&grep, &q);
        let truth = reference.search(&q);
        let r = compare(&q.id, &a, &b, Some(&truth), None);
        if r.status != Status::Agree {
            failures.push(format!("{} {pattern:?}: {r:?}", q.id));
        }
        if class == C8 {
            assert!(a.is_empty(), "{}: zero-hit query has hits", q.id);
        }
        nonzero += usize::from(!a.is_empty());
    }
    assert!(
        failures.is_empty(),
        "disagreements:\n{}",
        failures.join("\n")
    );
    assert!(nonzero >= 45, "only {nonzero} queries have hits");

    // A counted repetition of a bare class compiles (it is emitted unwrapped)
    // and agrees with rg.
    let q = query("C7-long-class", C7, r"n.{2000}", true, true, None);
    let hits = run(&rg, &q);
    assert!(!hits.is_empty());
    assert_eq!(run(&grep, &q), hits);

    // A tool failure (here PCRE2's compile size limit on a repeated group)
    // is an error, never an empty answer.
    let q = query("C7-too-big", C7, r"(n.){2000}", true, true, None);
    let err = grep.search(&q, &SearchOpts::exhaustive()).unwrap_err();
    assert!(format!("{err:#}").contains("too large"), "{err:#}");
}

#[test]
fn topk_answers_are_sound_and_agree() {
    let data = tempfile::tempdir().unwrap();
    let m = fixtures::build(&data.path().join("fixtures")).unwrap();
    let dir = data.path().join("index");
    std::fs::create_dir_all(&dir).unwrap();
    let mut rg = RgOracle::legacy_d2();
    rg.index(&m, &dir).unwrap();
    let mut grep = GrepOracle::legacy_d2();
    grep.open(&m, &dir).unwrap();
    for (pattern, k) in [("err", 2), ("e", 5), ("nil", 1), ("HttpClient", 100)] {
        let q = query("topk", C3, pattern, false, true, None);
        let truth = run(&rg, &q);
        let opts = SearchOpts {
            k: Some(k),
            ..SearchOpts::default()
        };
        let a: lanternfish_core::HitSet = rg.search(&q, &opts).unwrap().hits.into_iter().collect();
        let b: lanternfish_core::HitSet =
            grep.search(&q, &opts).unwrap().hits.into_iter().collect();
        assert_eq!(a, b, "{pattern} k={k}");
        let r = compare(&q.id, &truth, &run(&grep, &q), Some(&a), Some(k));
        assert_eq!(r.status, Status::Agree, "{pattern} k={k}: {r:?}");
    }
}
