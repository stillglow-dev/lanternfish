//! Parser table tests: accepted forms with their compiled shape, and every
//! refused construct with its code.

use super::*;
use crate::program::CNode::{self, *};

/// A compact rendering: atoms as `pattern/flags`, filters as `kind=value`.
fn show(s: &str) -> String {
    show_with(s, Defaults::default())
}

fn show_with(s: &str, d: Defaults) -> String {
    match parse(s, d) {
        Err(e) => format!("ERR {}", e.code.as_str()),
        Ok(p) => {
            let atoms: Vec<String> = p
                .program
                .atoms()
                .iter()
                .map(|q| {
                    format!(
                        "{}/{}{}",
                        q.pattern,
                        if q.is_regex { "r" } else { "l" },
                        if q.case_sensitive { "s" } else { "i" }
                    )
                })
                .collect();
            fn node(n: &CNode) -> String {
                match n {
                    Atom(i) => format!("{i}"),
                    Not(x) => format!("!{}", node(x)),
                    And(xs) => format!("({})", xs.iter().map(node).collect::<Vec<_>>().join(" & ")),
                    Or(xs) => format!("({})", xs.iter().map(node).collect::<Vec<_>>().join(" | ")),
                }
            }
            format!(
                "{} :: {}{}{}",
                atoms.join(", "),
                node(p.program.content()),
                match p.select {
                    None => "",
                    Some(Select::Repo) => " select=repo",
                    Some(Select::File) => " select=file",
                },
                match &p.rev {
                    None => String::new(),
                    Some(r) => format!(" rev={}", r.join(",")),
                }
            )
        }
    }
}

#[test]
fn accepted() {
    let cases: &[(&str, &str)] = &[
        ("foo", "foo/ri :: 0"),
        ("Foo", "Foo/rs :: 0"),
        (r"\Sfoo", r"\Sfoo/ri :: 0"),
        ("foo bar", "foo/ri, bar/ri :: (0 & 1)"),
        ("foo or bar", "foo/ri, bar/ri :: (0 | 1)"),
        // AND binds tighter than OR.
        ("a b or c", "a/ri, b/ri, c/ri :: ((0 & 1) | 2)"),
        ("a or b c", "a/ri, b/ri, c/ri :: (0 | (1 & 2))"),
        ("a (b or c)", "a/ri, b/ri, c/ri :: (0 & (1 | 2))"),
        // NOT applies to one term.
        ("a -b c", "a/ri, b/ri, c/ri :: (0 & !1 & 2)"),
        ("a -(b or c)", "a/ri, b/ri, c/ri :: (0 & !(1 | 2))"),
        ("case:yes foo", "foo/rs :: 0"),
        ("case:no FOO", "FOO/ri :: 0"),
        (
            r#"content:"if err != nil \\{""#,
            r"if err != nil \{/ri :: 0",
        ),
        (r#""a b""#, "a b/ri :: 0"),
        (r#"c:"say \"hi\"""#, r#"say "hi"/ri :: 0"#),
        ("std::vec", "std::vec/ri :: 0"),
        ("http://x", "http://x/ri :: 0"),
        ("foo(bar)", "foo(bar)/ri :: 0"),
        ("(foo(bar))", "foo(bar)/ri :: 0"),
        ("a-b", "a-b/ri :: 0"),
        ("- x", "-/ri, x/ri :: (0 & 1)"),
        ("repo:alpha foo", "foo/ri :: 0"),
        ("-repo:alpha foo", "foo/ri :: 0"),
        ("(file:a or file:b) foo", "foo/ri :: 0"),
        ("-(file:a or file:b) foo", "foo/ri :: 0"),
        ("lang:go foo", "foo/ri :: 0"),
        ("select:repo foo", "foo/ri :: 0 select=repo"),
        ("foo select:file", "foo/ri :: 0 select=file"),
        ("regex:a.b", "a.b/ri :: 0"),
        ("((a))", "a/ri :: 0"),
        // Settings apply to the whole query, also from an OR branch.
        ("case:yes a or b", "a/rs, b/rs :: (0 | 1)"),
        ("a or select:file b", "a/ri, b/ri :: (0 | 1) select=file"),
        ("(a b) c", "a/ri, b/ri, c/ri :: (0 & 1 & 2)"),
    ];
    for (q, want) in cases {
        assert_eq!(&show(q), want, "{q:?}");
    }
    // Request defaults: literal terms and an explicit case.
    let lit = Defaults {
        regex: false,
        case_sensitive: Some(true),
    };
    assert_eq!(show_with("a.b regex:c.d", lit), "a.b/ls, c.d/rs :: (0 & 1)");
    assert_eq!(show_with("case:no a", lit), "a/li :: 0");
}

#[test]
fn refused() {
    let cases: &[(&str, &str)] = &[
        ("", "invalid_query"),
        ("   ", "invalid_query"),
        ("()", "invalid_query"),
        ("(a", "invalid_query"),
        ("a)", "invalid_query"),
        // A leading `(` opens a group; text glued to its `)` is refused,
        // never read as a separate AND term.
        ("(get|set)Value", "invalid_query"),
        ("-(get|set)Value handler", "invalid_query"),
        ("x (get|set)Value", "invalid_query"),
        ("(a)(b)", "invalid_query"),
        ("(a)-b", "invalid_query"),
        ("a or", "invalid_query"),
        ("or a", "invalid_query"),
        ("a or or b", "invalid_query"),
        ("--a", "invalid_query"),
        ("\"a", "invalid_query"),
        ("file:", "invalid_query"),
        ("-foo", "invalid_query"),
        ("foo or -bar", "invalid_query"),
        ("file:x", "invalid_query"),
        ("repo:x -foo", "invalid_query"),
        ("lang:cobol foo", "invalid_query"),
        ("case:maybe foo", "invalid_query"),
        ("case:yes case:no foo", "invalid_query"),
        ("-case:yes foo", "invalid_query"),
        ("repo:( foo", "invalid_query"),
        ("a*", "invalid_query"),
        ("(?i)a", "invalid_query"),
        ("foo OR bar", "unsupported_query"),
        ("foo AND bar", "unsupported_query"),
        ("foo and bar", "unsupported_query"),
        ("NOT foo", "unsupported_query"),
        ("foo or file:x", "unsupported_query"),
        ("(foo file:x) or bar", "unsupported_query"),
        ("(file:a or repo:b) foo", "unsupported_query"),
        ("(case:yes or a) b", "unsupported_query"),
        ("a or case:yes", "invalid_query"),
        ("branch:main foo", "unsupported_query"),
        ("b:main foo", "unsupported_query"),
        ("type:file foo", "unsupported_query"),
        ("sym:Foo", "unsupported_query"),
        ("archived:no foo", "unsupported_query"),
        ("fork:no foo", "unsupported_query"),
        ("visibility:public foo", "unsupported_query"),
        ("meta.team:x foo", "unsupported_query"),
        ("repo:has.path(go.mod) foo", "unsupported_query"),
        ("file:has.content(x) foo", "unsupported_query"),
        ("select:symbol foo", "unsupported_query"),
        (r#""(?=a)b""#, "unsupported_regex"),
        (r#""(a)\\1""#, "unsupported_regex"),
        // A leading `(` opens a group: quote a regex that starts with one.
        ("(?=a)b", "invalid_query"),
    ];
    for (q, want) in cases {
        assert_eq!(show(q), format!("ERR {want}"), "{q:?}");
    }
    // Every refusal carries a hint or a detail naming only the input.
    for q in ["branch:main foo", "b:main foo"] {
        let h = parse(q, Defaults::default()).unwrap_err().hint.unwrap();
        // D63 item 7: not aliases; the hint names `rev:` beside `refs`.
        assert!(h.contains("refs") && h.contains("rev:"), "{h}");
    }
    let e = parse("lang:cobol foo", Defaults::default()).unwrap_err();
    assert!(e.hint.unwrap().contains("rust"));
    let too_many = vec!["a"; MAX_TERMS + 1].join(" ");
    assert_eq!(show(&too_many), "ERR invalid_query");
    let deep = format!(
        "{}a{}",
        "(".repeat(MAX_DEPTH + 1),
        ")".repeat(MAX_DEPTH + 1)
    );
    assert_eq!(show(&deep), "ERR invalid_query");
}

/// D63 items 1 to 3: `rev:` values are `refs` entries, in order, with the
/// negated globs last.
#[test]
fn rev_accepted() {
    let cases: &[(&str, &str)] = &[
        ("rev:main foo", "foo/ri :: 0 rev=main"),
        ("foo rev:main", "foo/ri :: 0 rev=main"),
        ("revision:main foo", "foo/ri :: 0 rev=main"),
        ("rev:refs/heads/main foo", "foo/ri :: 0 rev=refs/heads/main"),
        ("rev:HEAD foo", "foo/ri :: 0 rev=HEAD"),
        ("rev:tags/v1.0 foo", "foo/ri :: 0 rev=tags/v1.0"),
        ("rev:heads/release/* foo", "foo/ri :: 0 rev=heads/release/*"),
        ("rev:refs/tags/** foo", "foo/ri :: 0 rev=refs/tags/**"),
        // A lone negated glob (the `refs` rule: it starts from every ref).
        ("rev:!heads/wip/** foo", "foo/ri :: 0 rev=!heads/wip/**"),
        // Quoted.
        (r#"rev:"main" foo"#, "foo/ri :: 0 rev=main"),
        (
            r#"rev:"!heads/wip/**" foo"#,
            "foo/ri :: 0 rev=!heads/wip/**",
        ),
        // One OR group of rev: terms, read in order.
        (
            "(rev:main or rev:heads/release/*) foo",
            "foo/ri :: 0 rev=main,heads/release/*",
        ),
        (
            "foo (rev:b or rev:a or revision:c)",
            "foo/ri :: 0 rev=b,a,c",
        ),
        ("foo (rev:b or (rev:a or rev:c))", "foo/ri :: 0 rev=b,a,c"),
        ("((rev:main)) foo", "foo/ri :: 0 rev=main"),
        // Negated globs go after the positive entries, in the order written.
        (
            "rev:!tags/*-rc* foo (rev:main or rev:tags/*) rev:!heads/wip/**",
            "foo/ri :: 0 rev=main,tags/*,!tags/*-rc*,!heads/wip/**",
        ),
        (
            "rev:!heads/a/* rev:!heads/b/* foo",
            "foo/ri :: 0 rev=!heads/a/*,!heads/b/*",
        ),
        // A parenthesized top-level AND is still top level.
        ("(rev:main foo) bar", "foo/ri, bar/ri :: (0 & 1) rev=main"),
        // Not a regex, and case: does not apply to it; the value is kept
        // as written.
        ("case:no rev:Main Foo", "Foo/ri :: 0 rev=Main"),
        ("rev:v1.0 foo", "foo/ri :: 0 rev=v1.0"),
        // Beside filters and settings.
        (
            "repo:alpha rev:main select:file foo",
            "foo/ri :: 0 select=file rev=main",
        ),
        // A content term that only looks like the field.
        (r#""rev:main" foo"#, "rev:main/ri, foo/ri :: (0 & 1)"),
        ("prev:main", "prev:main/ri :: 0"),
    ];
    for (q, want) in cases {
        assert_eq!(&show(q), want, "{q:?}");
    }
    assert!(
        parse("foo", Defaults::default()).unwrap().rev.is_none(),
        "no rev: term is None, not an empty list"
    );
}

/// D63 items 2 to 4: every refused `rev:` form, with its code and rewrite.
#[test]
fn rev_refused() {
    // (query, code, a piece of the hint or detail)
    let cases: &[(&str, &str, &str)] = &[
        // Two juxtaposed positive terms: AND would mean a file on both refs.
        ("rev:a rev:b foo", "unsupported_query", "(rev:a or rev:b)"),
        ("rev:a foo rev:b", "unsupported_query", "(rev:a or rev:b)"),
        (
            "rev:a (rev:b or rev:c) foo",
            "unsupported_query",
            "(rev:a or rev:b)",
        ),
        (
            "(rev:a or rev:b) (rev:c or rev:d) foo",
            "unsupported_query",
            "(rev:a or rev:b)",
        ),
        ("(rev:a rev:b) foo", "unsupported_query", "(rev:a or rev:b)"),
        // In an OR branch with any other term: never lifted out.
        ("rev:a or foo", "unsupported_query", "top-level AND term"),
        (
            "rev:a foo or bar",
            "unsupported_query",
            "top-level AND term",
        ),
        (
            "(rev:a or foo) bar",
            "unsupported_query",
            "top-level AND term",
        ),
        (
            "(rev:a or file:x) bar",
            "unsupported_query",
            "top-level AND term",
        ),
        (
            "(rev:a or case:yes) bar",
            "unsupported_query",
            "top-level AND term",
        ),
        (
            "bar (foo or (rev:a baz))",
            "unsupported_query",
            "top-level AND term",
        ),
        (
            "case:yes rev:a or foo",
            "unsupported_query",
            "top-level AND term",
        ),
        // Negation is spelled inside the value.
        (
            "-rev:main foo",
            "unsupported_query",
            "write `rev:!x`; a negated value must be a glob with its namespace",
        ),
        (
            "-rev:!heads/x/* foo",
            "unsupported_query",
            "write `rev:!x`; a negated value must be a glob with its namespace",
        ),
        (
            "-revision:main foo",
            "unsupported_query",
            "write `rev:!x`; a negated value must be a glob with its namespace",
        ),
        (
            "-(rev:a or rev:b) foo",
            "unsupported_query",
            "negated group",
        ),
        ("-(rev:a foo) bar", "unsupported_query", "negated group"),
        // A negated glob inside the OR group.
        (
            "(rev:main or rev:!heads/wip/**) foo",
            "unsupported_query",
            "beside the group",
        ),
        // Empty.
        ("rev: foo", "invalid_query", "rev:main"),
        ("foo rev:", "invalid_query", "rev:main"),
        (r#"rev:"" foo"#, "invalid_query", "rev:main"),
        // Revision predicates.
        (
            "rev:at.time(2026-01-01) foo",
            "unsupported_query",
            "predicates",
        ),
        ("rev:at.commit(abc) foo", "unsupported_query", "predicates"),
        // With a space the unquoted value is cut before its `)`.
        (
            "rev:at.time(2021-01-30, main) foo",
            "unsupported_query",
            "`rev:at.time(2021-01-30,`: revision predicates are not supported",
        ),
        (
            "rev:at.time(2 years ago)",
            "unsupported_query",
            "`rev:at.time(2`: revision predicates are not supported",
        ),
        (
            r#"rev:"at.time(2 years ago)" foo"#,
            "unsupported_query",
            "predicates",
        ),
        ("rev:at.time(12:00) foo", "unsupported_query", "predicates"),
        // Sourcegraph's forms.
        (
            "rev:*refs/heads/x/* foo",
            "unsupported_query",
            "drop the leading `*`",
        ),
        (
            "rev:*heads/x foo",
            "unsupported_query",
            "drop the leading `*`",
        ),
        (
            "rev:*tags/x foo",
            "unsupported_query",
            "drop the leading `*`",
        ),
        (
            "rev:**heads/x foo",
            "unsupported_query",
            "drop the leading `*`",
        ),
        // What is left would be refused too.
        ("rev:*refs/* foo", "unsupported_query", REV_GLOB_HINT),
        ("rev:*refs/ foo", "unsupported_query", REV_GLOB_HINT),
        ("rev:*heads/ foo", "unsupported_query", REV_GLOB_HINT),
        // Without a namespace after it, dropping the `*` would not help.
        ("rev:* foo", "unsupported_query", REV_GLOB_HINT),
        ("rev:*-rc foo", "unsupported_query", REV_GLOB_HINT),
        ("rev:*!refs/heads/x/* foo", "unsupported_query", "rev:!"),
        ("rev:a:b foo", "unsupported_query", "OR group"),
        ("rev:main:*refs/tags/* foo", "unsupported_query", "OR group"),
        (
            "repo:alpha@main foo",
            "unsupported_query",
            "`repo:alpha@main` names a revision",
        ),
        (
            "-repo:alpha@v1.0 foo",
            "unsupported_query",
            "`repo:alpha@v1.0` names a revision",
        ),
        (
            "r:alpha@main:dev foo",
            "unsupported_query",
            "`repo:alpha@main:dev` names a revision",
        ),
        (
            "repo:alpha@main foo",
            "unsupported_query",
            "name the revision apart from repo: (search_code takes a `rev:` term or the refs parameter)",
        ),
        // Syntax errors are the parameter's own (`canon`), with its rule.
        ("rev:a..b foo", "invalid_ref", "rule: dot_dot"),
        ("rev:refs/pull/1 foo", "invalid_ref", "rule: namespace"),
        // A glob needs its namespace, negated or not.
        ("rev:rel* foo", "invalid_ref", "rule: glob_needs_namespace"),
        ("rev:!main foo", "invalid_ref", "rule: glob_needs_namespace"),
        ("rev:! foo", "invalid_ref", "rule: empty"),
        // The whole query is rev: terms: no content term.
        ("rev:main", "invalid_query", "content term"),
        ("rev:a or rev:b", "invalid_query", "content term"),
    ];
    for (q, code, piece) in cases {
        let e = match parse(q, Defaults::default()) {
            Err(e) => e,
            Ok(p) => panic!("{q:?} parsed: rev={:?}", p.rev),
        };
        assert_eq!(e.code.as_str(), *code, "{q:?}");
        // Detail and hint as written (not their JSON escaping).
        let text = format!(
            "{} | {}",
            e.detail.clone().unwrap_or_default(),
            e.hint.clone().unwrap_or_default()
        );
        assert!(text.contains(piece), "{q:?}: {text}");
        if *code == "unsupported_query" {
            assert!(e.hint.is_some(), "no rewrite for {q:?}");
        }
        // The parameter's code answers the same for the same value.
        if *code == "invalid_ref" {
            let v = q
                .strip_prefix("rev:")
                .unwrap()
                .strip_suffix(" foo")
                .unwrap();
            let own = if v.starts_with('!') || v.contains('*') {
                crate::canon::ref_glob(v).map(|_| ()).unwrap_err()
            } else {
                crate::canon::ref_arg(v).map(|_| ()).unwrap_err()
            };
            // But for the hint of a glob without a namespace, which is in
            // each one's own syntax.
            let mut own = ToolError::from(own);
            if own.hint.as_deref() == Some(crate::canon::REF_GLOB_HINT) {
                own.hint = Some(REV_GLOB_HINT.to_string());
            }
            assert_eq!(own.to_json(), e.to_json(), "{q:?}");
        }
    }
    // A repo regex with `@` in a character class is still a regex, and it
    // is how a repo id that contains `@` is matched (the hint says so).
    assert_eq!(show("repo:[@a]lpha foo"), "foo/ri :: 0");
    let p = parse("repo:team[@]host/web foo", Defaults::default()).unwrap();
    assert!(p.program.repo_may_pass("team@host/web"));
    let e = parse("repo:team@host/web foo", Defaults::default()).unwrap_err();
    assert!(e.hint.unwrap().contains("`[@]`"));
    // rev: terms count toward MAX_TERMS.
    let many = format!("({}) foo", vec!["rev:main"; MAX_TERMS].join(" or "));
    assert_eq!(show(&many), "ERR invalid_query");
    let fits = format!("({}) foo", vec!["rev:main"; MAX_TERMS - 1].join(" or "));
    assert_eq!(
        parse(&fits, Defaults::default())
            .unwrap()
            .rev
            .unwrap()
            .len(),
        MAX_TERMS - 1
    );
}

#[test]
fn filters_evaluate_per_occurrence() {
    let p = parse(
        "-(file:_test\\.go$ or file:^vendor/) repo:alpha lang:go x",
        Defaults::default(),
    )
    .unwrap()
    .program;
    assert!(p.occ_passes("fixtures/alpha", "src/main.go"));
    assert!(!p.occ_passes("fixtures/alpha", "src/main_test.go"));
    assert!(!p.occ_passes("fixtures/alpha", "vendor/x.go"));
    assert!(!p.occ_passes("fixtures/alpha", "src/lib.rs"));
    assert!(!p.occ_passes("fixtures/beta", "src/main.go"));
    assert!(p.repo_may_pass("fixtures/alpha-fork"));
    assert!(!p.repo_may_pass("fixtures/edge"));
    // case:auto applies to filter values too.
    let p = parse("repo:Alpha x", Defaults::default()).unwrap().program;
    assert!(!p.repo_may_pass("fixtures/alpha"));
    let p = parse("repo:alpha x", Defaults::default()).unwrap().program;
    assert!(p.repo_may_pass("fixtures/ALPHA"));
}

#[test]
fn group_followed_by_text_needs_quotes_or_a_space() {
    // The refusal says how to write it.
    let e = parse("(get|set)Value", Defaults::default()).unwrap_err();
    assert!(
        e.to_json().to_string().contains("quote it"),
        "{}",
        e.to_json()
    );
    // Quoted: one regex atom.
    assert_eq!(show("\"(get|set)Value\""), "(get|set)Value/rs :: 0");
    // With a space: a group, then a term.
    assert_eq!(
        show("(get or set) Value"),
        "get/ri, set/ri, Value/rs :: ((0 | 1) & 2)"
    );
    // Inside a term the parentheses are the regex's own.
    assert_eq!(show("x(get|set)Value"), "x(get|set)Value/rs :: 0");
    // `)` then `)` or the end is fine.
    assert_eq!(show("((a))"), "a/ri :: 0");
}

/// D3 for filters (design §17.1, LOW 2): `repo:` and `file:` compile like
/// content atoms, with Unicode off, over the bytes.
#[test]
fn filters_fold_ascii_only() {
    let prog = |s: &str| parse(s, Defaults::default()).unwrap().program;
    // KELVIN SIGN (U+212A) and LONG S (U+017F) are not `k` / `s`, in
    // either direction, under case:no.
    let p = prog("case:no file:k x");
    assert!(p.occ_passes("r", "src/k.go"));
    assert!(p.occ_passes("r", "src/K.go"));
    assert!(!p.occ_passes("r", "src/\u{212A}.go"));
    let p = prog("case:no file:\u{212A} x");
    assert!(!p.occ_passes("r", "src/k.go"));
    assert!(!p.occ_passes("r", "src/K.go"));
    assert!(p.occ_passes("r", "src/\u{212A}.go"));
    let p = prog("case:no repo:/s$ x");
    assert!(!p.repo_may_pass("fixtures/\u{17F}"));
    assert!(p.repo_may_pass("fixtures/S"));
    // A negated filter does not over-exclude the look-alike.
    let p = prog("case:no -file:k x");
    assert!(p.occ_passes("r", "src/\u{212A}.go"));
    assert!(!p.occ_passes("r", "src/K.go"));
    // A non-ASCII literal still matches its own UTF-8 bytes, and only
    // them (no Unicode folding of É to é).
    let p = prog("case:no file:é x");
    assert!(p.occ_passes("r", "docs/é.md"));
    assert!(!p.occ_passes("r", "docs/É.md"));
    // `.` is one byte: `^.$` does not match a two-byte character.
    let p = prog(r"file:^.$ x");
    assert!(p.occ_passes("r", "a"));
    assert!(!p.occ_passes("r", "é"));
    let p = prog(r"file:^..$ x");
    assert!(p.occ_passes("r", "é"));
    // Unicode classes are refused, not silently narrowed.
    assert_eq!(
        parse(r"file:\p{L} x", Defaults::default())
            .unwrap_err()
            .code
            .as_str(),
        "invalid_query"
    );
}

const TYPE_TEXT: &str = "use mode: \"files\" (type:file) or mode: \"repo_counts\" (type:repo)";
const GENERAL_LEAD: &str = "to search for this text, put the term in double quotes, with a \
     backslash before each `\"` and `\\` in it";
const GENERAL_LEAD_REGEX: &str = "to search for this text, put a backslash before each regex \
     metacharacter in the term (`\\.+*?()|[]{}^$#&-~`), then put it in double quotes, with a \
     backslash before each `\"` and `\\` in it";

const LITERAL: Defaults = Defaults {
    regex: false,
    case_sensitive: None,
};

/// The start of a hint that gives the term back in quotes. `quoted` is the
/// rewrite as the caller would type it.
fn lead(quoted: &str) -> String {
    format!("to search for this text, write `{quoted}`")
}

fn commit_hint(lead: &str) -> String {
    format!(
        "{lead}; commit and diff search is not available on this server's tool set; \
         otherwise drop the term (compare_revisions lists the changes between two refs)"
    )
}

fn context_hint(lead: &str) -> String {
    format!(
        "{lead}; search contexts are not available, so otherwise drop the term and name the \
         repos with repo: terms, or with scope.repos and refs where the call has them"
    )
}

fn miscased_hint(lead: &str, lower: &str) -> String {
    if matches!(lower, "rev" | "revision") {
        format!(
            "{lead}; field names are lower-case, and the field is `{lower}:` where the call \
             takes it (search_code and explain_query; elsewhere the refs are the call's own)"
        )
    } else if lower == "select" {
        format!(
            "{lead}; field names are lower-case, and the field is `select:` where the call \
             takes it (search_code and explain_query; /api/search has no select:, so drop the \
             term there and use search_code's mode)"
        )
    } else {
        format!("{lead}; field names are lower-case, so for the field write `{lower}:`")
    }
}

fn refusal_of(q: &str) -> ToolError {
    match parse(q, Defaults::default()) {
        Err(e) => e,
        Ok(_) => panic!("{q:?} parsed"),
    }
}

/// The rewrite a hint leads with.
fn rewrite_in(hint: &str) -> &str {
    let rest = hint
        .strip_prefix("to search for this text, write `")
        .unwrap_or_else(|| panic!("no rewrite in {hint:?}"));
    &rest[..rest.find("`; ").unwrap()]
}

/// The hint every name of [`RESERVED`] gets for `name:x`, by kind. The
/// table is the parser's own, so a name added there is tested here.
fn hint_of(name: &str, kind: Reserved, neg: &str) -> String {
    match kind {
        Reserved::Branch => "use rev: with a ref name or glob, e.g. rev:main or \
                             rev:heads/release/*, or the refs parameter, e.g. refs: \
                             [\"refs/heads/main\"] or [\"refs/heads/release/*\"]"
            .into(),
        Reserved::Type => TYPE_TEXT.into(),
        Reserved::Symbol => {
            "symbol search is not available; search the definition text, e.g. `func Name\\(`".into()
        }
        Reserved::RepoMeta => "repo metadata filters are not available yet; drop the term".into(),
        Reserved::Setting => "use the request parameters (k, mode, regex) instead".into(),
        Reserved::Context => context_hint(&lead(&format!("{neg}\"{name}:x\""))),
        Reserved::Commit => commit_hint(&lead(&format!("{neg}\"{name}:x\""))),
    }
}

/// Every reserved name, from the parser's one table: refused with a value
/// after one colon, with its kind's hint; text behind any prefix; and with
/// a second colon or no value, text for the R31 names and refused, as it
/// always was, for the older ones.
#[test]
fn every_reserved_name_is_refused_with_its_hint() {
    // The R31 names (D69) are all in the table.
    for n in [
        "context",
        "author",
        "committer",
        "before",
        "until",
        "after",
        "since",
        "message",
        "msg",
        "m",
    ] {
        let kind = RESERVED.iter().find(|(r, _)| *r == n).map(|(_, k)| *k);
        assert!(kind.is_some_and(Reserved::needs_value), "{n}");
    }
    for (name, kind) in RESERVED {
        for q in [
            format!("{name}:x foo"),
            format!("foo {name}:x"),
            format!("-{name}:x foo"),
            format!("foo or {name}:x"),
            format!("(foo {name}:x)"),
            format!("foo ({name}:x or bar)"),
        ] {
            let e = refusal_of(&q);
            assert_eq!(e.code.as_str(), "unsupported_query", "{q:?}");
            assert_eq!(
                e.detail.as_deref(),
                Some(format!("`{name}:` is not in the query subset").as_str()),
                "{q:?}"
            );
            // A negated term's rewrite keeps its `-` (backlog R60).
            let neg = if q.starts_with('-') { "-" } else { "" };
            assert_eq!(e.hint, Some(hint_of(name, *kind, neg)), "{q:?}");
        }
        // Behind a prefix the name is part of a word.
        for p in ["x", "my_", "a.", "sub"] {
            let t = format!("{p}{name}:x");
            let sens = if t.chars().any(char::is_uppercase) {
                "rs"
            } else {
                "ri"
            };
            assert_eq!(show(&t), format!("{t}/{sens} :: 0"), "{t}");
        }
        let soft = [
            (
                format!("{name}::Kind foo"),
                format!("{name}::Kind/rs, foo/ri :: (0 & 1)"),
            ),
            (
                format!("{name}: foo"),
                format!("{name}:/ri, foo/ri :: (0 & 1)"),
            ),
            (
                format!("foo {name}:"),
                format!("foo/ri, {name}:/ri :: (0 & 1)"),
            ),
            (
                format!("(foo or {name}:)"),
                format!("foo/ri, {name}:/ri :: (0 | 1)"),
            ),
            (
                format!("(foo {name}:) bar"),
                format!("foo/ri, {name}:/ri, bar/ri :: (0 & 1 & 2)"),
            ),
        ];
        for (q, want) in soft {
            if kind.needs_value() {
                assert_eq!(show(&q), want, "{q:?}");
            } else {
                // Older than R31, unchanged: refused whatever follows.
                assert_eq!(show(&q), "ERR unsupported_query", "{q:?}");
            }
        }
    }
    assert_eq!(
        refusal_of("meta.team:x foo").hint.as_deref(),
        Some("repo metadata filters are not available yet; drop the term")
    );
}

/// R31 (D69): the search-context and commit-search terms of a migrated
/// query are refused, never searched as text, and the hint leads with the
/// caller's own term in quotes.
#[test]
fn migrated_terms_are_refused() {
    // (query, the name in the detail, the hint)
    let c = |q: &str| commit_hint(&lead(q));
    let x = |q: &str| context_hint(&lead(q));
    let cases: Vec<(&str, &str, String)> = vec![
        ("context:global foo", "context", x("\"context:global\"")),
        (
            "foo context:@team/web",
            "context",
            x("\"context:@team/web\""),
        ),
        ("-context:global foo", "context", x("-\"context:global\"")),
        ("foo or context:x", "context", x("\"context:x\"")),
        ("(foo context:x)", "context", x("\"context:x\"")),
        ("context:\"a b\" foo", "context", x("\"context:a b\"")),
        ("author:alice foo", "author", c("\"author:alice\"")),
        ("committer:bob foo", "committer", c("\"committer:bob\"")),
        (
            "before:2024-01-01 foo",
            "before",
            c(r#""before:2024\\-01\\-01""#),
        ),
        (
            "before:\"last week\" foo",
            "before",
            c("\"before:last week\""),
        ),
        (
            "until:2024-01-01 foo",
            "until",
            c(r#""until:2024\\-01\\-01""#),
        ),
        ("after:yesterday foo", "after", c("\"after:yesterday\"")),
        ("since:yesterday foo", "since", c("\"since:yesterday\"")),
        ("message:fix foo", "message", c("\"message:fix\"")),
        ("msg:fix foo", "msg", c("\"msg:fix\"")),
        ("m:fix foo", "m", c("\"m:fix\"")),
        // Code that only looks like a commit term: the way out is first.
        ("before:absolute", "before", c("\"before:absolute\"")),
        ("m:oMath", "m", c("\"m:oMath\"")),
        ("m:=make", "m", c("\"m:=make\"")),
        ("before:12:30", "before", c("\"before:12:30\"")),
        ("foo (author:a or author:b)", "author", c("\"author:a\"")),
        // `type:` by value: the commit hint for diff and commit, the mode
        // hint for every other value.
        ("type:diff foo", "type", c("\"type:diff\"")),
        ("type:commit foo", "type", c("\"type:commit\"")),
        ("t:diff foo", "t", c("\"t:diff\"")),
        ("t:commit foo", "t", c("\"t:commit\"")),
        ("type:\"diff\" foo", "type", c("\"type:diff\"")),
        ("foo (type:commit or bar)", "type", c("\"type:commit\"")),
        ("(foo type:commit)", "type", c("\"type:commit\"")),
        ("-type:diff foo", "type", c("-\"type:diff\"")),
        ("type:commit author:alice foo", "type", c("\"type:commit\"")),
        ("type:file foo", "type", TYPE_TEXT.into()),
        ("type:repo foo", "type", TYPE_TEXT.into()),
        ("t:file foo", "t", TYPE_TEXT.into()),
        ("type:symbol foo", "type", TYPE_TEXT.into()),
        ("type:path foo", "type", TYPE_TEXT.into()),
        ("type:diffs foo", "type", TYPE_TEXT.into()),
        // Older than R31, unchanged: `type` is refused whatever follows.
        ("type: foo", "type", TYPE_TEXT.into()),
        ("type::X foo", "type", TYPE_TEXT.into()),
    ];
    for (q, name, hint) in &cases {
        let e = refusal_of(q);
        assert_eq!(e.code.as_str(), "unsupported_query", "{q:?}");
        assert_eq!(
            e.detail.as_deref(),
            Some(format!("`{name}:` is not in the query subset").as_str()),
            "{q:?}"
        );
        assert_eq!(e.hint.as_ref(), Some(hint), "{q:?}");
    }
    // In quotes each is text, one atom, as written.
    for t in [
        "context:global",
        "author:alice",
        "committer:bob",
        "before:2024-01-01",
        "until:2024-01-01",
        "after:yesterday",
        "since:yesterday",
        "message:fix",
        "msg:fix",
        "m:fix",
        "type:diff",
        "type:commit",
    ] {
        assert_eq!(show(&format!("\"{t}\"")), format!("{t}/ri :: 0"), "{t}");
        assert_eq!(
            show(&format!("content:\"{t}\" foo")),
            format!("{t}/ri, foo/ri :: (0 & 1)"),
            "{t}"
        );
    }
    // Text, as before R31: a second colon, a bare name, a longer word.
    for (q, want) in [
        ("message::Kind", "message::Kind/rs :: 0"),
        ("context::Context", "context::Context/rs :: 0"),
        ("after::x", "after::x/ri :: 0"),
        ("m::x", "m::x/ri :: 0"),
        ("message: String", "message:/ri, String/rs :: (0 & 1)"),
        (
            "the author: alice",
            "the/ri, author:/ri, alice/ri :: (0 & 1 & 2)",
        ),
        ("(x or author:)", "x/ri, author:/ri :: (0 | 1)"),
        ("x context:", "x/ri, context:/ri :: (0 & 1)"),
        ("subcontext:x", "subcontext:x/ri :: 0"),
        ("my_author:x", "my_author:x/ri :: 0"),
        ("x.message:y", "x.message:y/ri :: 0"),
        ("li:after", "li:after/ri :: 0"),
        // A reserved name in another case, without a value directly after
        // one colon (backlog R40: with one it is refused).
        ("Author::new", "Author::new/rs :: 0"),
        ("Context::Context", "Context::Context/rs :: 0"),
        ("Type: Foo", "Type:/rs, Foo/rs :: (0 & 1)"),
        ("(x or Author:)", "x/ri, Author:/rs :: (0 | 1)"),
    ] {
        assert_eq!(show(q), want, "{q:?}");
    }
}

/// The rewrite a refusal leads with is a query that searches for exactly
/// the term's text in the request's mode (backlog R60): with quoted terms
/// literal (`regex: false`) the term in quotes; with quoted terms regexes
/// (the default) the term with every regex metacharacter escaped, then
/// quoted, so it parses to one atom whose pattern is `regex::escape` of the
/// text, which matches the text and nothing else. A negated term keeps its
/// `-`. A term that cannot be shown in a hint gets the general sentence of
/// its mode.
#[test]
fn the_suggested_rewrite_parses_to_the_terms_text() {
    // (query, the rewrite with regex: false, the rewrite with regex: true,
    // the text it searches for)
    let cases: &[(&str, &str, &str, &str)] = &[
        (
            "author:alice foo",
            r#""author:alice""#,
            r#""author:alice""#,
            "author:alice",
        ),
        (
            "-author:x foo",
            r#"-"author:x""#,
            r#"-"author:x""#,
            "author:x",
        ),
        (
            "(foo author:x)",
            r#""author:x""#,
            r#""author:x""#,
            "author:x",
        ),
        (
            "foo (bar or (author:x baz))",
            r#""author:x""#,
            r#""author:x""#,
            "author:x",
        ),
        // A quote in the term.
        (
            r#"author:"a \"b\" c" foo"#,
            r#""author:a \"b\" c""#,
            r#""author:a \"b\" c""#,
            r#"author:a "b" c"#,
        ),
        (
            r#"author:a"b c"d foo"#,
            r#""author:ab cd""#,
            r#""author:ab cd""#,
            "author:ab cd",
        ),
        // A backslash: unquoted it stays with its next character, and in
        // regex mode it is escaped with the rest.
        (
            r"message:a\.b foo",
            r#""message:a\\.b""#,
            r#""message:a\\\\\\.b""#,
            r"message:a\.b",
        ),
        (
            r#"message:"a\\.b" foo"#,
            r#""message:a\\.b""#,
            r#""message:a\\\\\\.b""#,
            r"message:a\.b",
        ),
        (r"m:\(x foo", r#""m:\\(x""#, r#""m:\\\\\\(x""#, r"m:\(x"),
        // Parentheses: the term's own, and a group's.
        (
            "author:f(x) foo",
            r#""author:f(x)""#,
            r#""author:f\\(x\\)""#,
            "author:f(x)",
        ),
        (
            "(author:f(x) foo)",
            r#""author:f(x)""#,
            r#""author:f\\(x\\)""#,
            "author:f(x)",
        ),
        (
            "(foo author:x) bar",
            r#""author:x""#,
            r#""author:x""#,
            "author:x",
        ),
        (
            "before:12:30",
            r#""before:12:30""#,
            r#""before:12:30""#,
            "before:12:30",
        ),
        ("m:=make", r#""m:=make""#, r#""m:=make""#, "m:=make"),
        (
            "type:\"diff\" foo",
            r#""type:diff""#,
            r#""type:diff""#,
            "type:diff",
        ),
        (
            "context:\"a b\" foo",
            r#""context:a b""#,
            r#""context:a b""#,
            "context:a b",
        ),
        ("Rev:main foo", r#""Rev:main""#, r#""Rev:main""#, "Rev:main"),
        (
            "-Repo:\"a b\" foo",
            r#"-"Repo:a b""#,
            r#"-"Repo:a b""#,
            "Repo:a b",
        ),
        (
            "(foo FILE:x\\.rs)",
            r#""FILE:x\\.rs""#,
            r#""FILE:x\\\\\\.rs""#,
            r"FILE:x\.rs",
        ),
        // H1 of R60: each of these, quoted as it was, was a regex: an
        // empty answer, an over-match or an invalid regex.
        (
            "after:content-[''] foo",
            r#""after:content-['']""#,
            r#""after:content\\-\\[''\\]""#,
            "after:content-['']",
        ),
        (
            "before:a.b",
            r#""before:a.b""#,
            r#""before:a\\.b""#,
            "before:a.b",
        ),
        ("m:[x foo", r#""m:[x""#, r#""m:\\[x""#, "m:[x"),
        (
            "author:(a foo",
            r#""author:(a""#,
            r#""author:\\(a""#,
            "author:(a",
        ),
        (
            "author:x) foo",
            r#""author:x)""#,
            r#""author:x\\)""#,
            "author:x)",
        ),
        (
            "foo -after:content-['']",
            r#"-"after:content-['']""#,
            r#"-"after:content\\-\\[''\\]""#,
            "after:content-['']",
        ),
        // Backlog R40: a reserved name in another case, and `L:`.
        (
            "Author:f(x) foo",
            r#""Author:f(x)""#,
            r#""Author:f\\(x\\)""#,
            "Author:f(x)",
        ),
        (
            "foo -After:content-['']",
            r#"-"After:content-['']""#,
            r#"-"After:content\\-\\[''\\]""#,
            "After:content-['']",
        ),
        (
            "-Type:diff foo",
            r#"-"Type:diff""#,
            r#"-"Type:diff""#,
            "Type:diff",
        ),
        (
            r"(foo Message:a\.b)",
            r#""Message:a\\.b""#,
            r#""Message:a\\\\\\.b""#,
            r"Message:a\.b",
        ),
        ("L:go foo", r#""L:go""#, r#""L:go""#, "L:go"),
        ("-R:f(x) foo", r#"-"R:f(x)""#, r#"-"R:f\\(x\\)""#, "R:f(x)"),
        ("M:new() foo", r#""M:new()""#, r#""M:new\\(\\)""#, "M:new()"),
        (
            "m:a*b+c?{2}|^$#&~ foo",
            r#""m:a*b+c?{2}|^$#&~""#,
            r#""m:a\\*b\\+c\\?\\{2\\}\\|\\^\\$\\#\\&\\~""#,
            "m:a*b+c?{2}|^$#&~",
        ),
    ];
    for (q, lit_rw, rx_rw, text) in cases {
        for (d, rw) in [(LITERAL, *lit_rw), (Defaults::default(), *rx_rw)] {
            let e = match parse(q, d) {
                Err(e) => e,
                Ok(_) => panic!("{q:?} parsed"),
            };
            assert_eq!(e.code.as_str(), "unsupported_query", "{q:?}");
            let hint = e.hint.unwrap();
            assert_eq!(rewrite_in(&hint), rw, "{q:?} {d:?}");
            // M1: in regex mode a term with a `\` gets a second reading,
            // the literal mode's rewrite, which parses as the regex the
            // caller may have meant; no other hint has one.
            let second = format!("`; if a backslash in it was a regex escape, write `{lit_rw}`; ");
            if d.regex && text.contains('\\') {
                assert!(hint.contains(&second), "{q:?}: {hint}");
                let p = parse(lit_rw.strip_prefix('-').unwrap_or(lit_rw), d).unwrap();
                assert_eq!(p.program.atoms()[0].pattern, *text, "{q:?}");
                assert!(p.program.atoms()[0].is_regex, "{q:?}");
            } else {
                assert!(!hint.contains("regex escape"), "{q:?} {d:?}: {hint}");
            }
            // Left out whole for a caller with no room: no fragment of
            // either reading survives.
            let rest = hint_without_rewrite(&hint).unwrap();
            assert!(hint.ends_with(rest), "{q:?}");
            assert!(
                !rest.contains('"') && !rest.contains("regex escape"),
                "{q:?}: {rest}"
            );
            let want = if d.regex {
                regex::escape(text)
            } else {
                text.to_string()
            };
            // The rewrite alone (without its `-`, which needs a positive
            // term beside it) is one atom: the escaped text in regex mode.
            let positive = rw.strip_prefix('-').unwrap_or(rw);
            let p =
                parse(positive, d).unwrap_or_else(|e| panic!("{q:?}: rewrite {positive:?}: {e:?}"));
            let atoms = p.program.atoms();
            assert_eq!(atoms.len(), 1, "{q:?}");
            assert_eq!(atoms[0].pattern, want, "{q:?} {d:?}");
            assert_eq!(atoms[0].is_regex, d.regex, "{q:?} {d:?}");
            assert!(p.program.filters().is_empty() && p.rev.is_none(), "{q:?}");
            if d.regex {
                // Matches the text, as a whole line, and only it.
                let r = regex::Regex::new(&format!("^(?:{want})$")).unwrap();
                assert!(r.is_match(text), "{q:?}");
            }
            // In place of the term, the query parses with that atom in it,
            // negated when the term was.
            let p = parse(&format!("zzz {rw}"), d).unwrap();
            assert_eq!(p.program.atoms()[1].pattern, want, "{q:?}");
            let formula = if rw.starts_with('-') {
                "(0 & !1)"
            } else {
                "(0 & 1)"
            };
            let shown = show_with(&format!("zzz {rw}"), d);
            assert!(shown.ends_with(&format!(" :: {formula}")), "{q:?}: {shown}");
        }
        // The `-` is the same in both modes.
        assert_eq!(lit_rw.starts_with('-'), rx_rw.starts_with('-'), "{q:?}");
    }
    // `author:a"b c"d` above: the lexer joins quoted and unquoted parts.
    // A term that a hint cannot show: over 256 bytes, or with a backtick
    // or a line break. The general sentence of the mode, and the rest of
    // the hint.
    let long = format!("author:{}", "x".repeat(300));
    for q in [
        format!("{long} foo"),
        "author:a`b foo".to_string(),
        "author:\"a\nb\" foo".to_string(),
        "Rev:a`b foo".to_string(),
    ] {
        for (d, lead) in [
            (LITERAL, GENERAL_LEAD),
            (Defaults::default(), GENERAL_LEAD_REGEX),
        ] {
            let hint = parse(&q, d).unwrap_err().hint.unwrap();
            assert!(
                hint == commit_hint(lead) || hint == miscased_hint(lead, "rev"),
                "{q:?}: {hint}"
            );
            // Both leads are left out whole for a caller with no room.
            let rest = hint_without_rewrite(&hint).unwrap();
            assert!(
                hint.ends_with(rest) && !rest.contains("double quotes"),
                "{q:?}"
            );
        }
    }
    // At the limit the term is shown.
    let fits = format!("author:{}", "x".repeat(256 - "author:".len()));
    assert_eq!(
        refusal_of(&format!("{fits} foo")).hint,
        Some(commit_hint(&lead(&format!("\"{fits}\""))))
    );
}

/// M1 of R60's read: in regex mode a term with a `\` gets both readings,
/// the exact text first, then the term as the regex it may have been (the
/// rewrite before R60); in literal mode one. Whole hints, pinned.
#[test]
fn a_backslash_term_gets_both_readings_in_regex_mode() {
    let both = |exact: &str, as_regex: &str| {
        format!(
            "to search for this text, write `{exact}`; if a backslash in it was a regex escape, \
             write `{as_regex}`"
        )
    };
    for (q, exact, as_regex) in [
        (
            r"message:a\.b foo",
            r#""message:a\\\\\\.b""#,
            r#""message:a\\.b""#,
        ),
        (r"m:\(x foo", r#""m:\\\\\\(x""#, r#""m:\\(x""#),
        (
            r#"message:"a\\.b" foo"#,
            r#""message:a\\\\\\.b""#,
            r#""message:a\\.b""#,
        ),
        (
            r"foo -message:a\.b",
            r#"-"message:a\\\\\\.b""#,
            r#"-"message:a\\.b""#,
        ),
    ] {
        assert_eq!(
            refusal_of(q).hint,
            Some(commit_hint(&both(exact, as_regex))),
            "{q:?}"
        );
        assert_eq!(
            parse(q, LITERAL).unwrap_err().hint,
            Some(commit_hint(&lead(as_regex))),
            "{q:?}"
        );
    }
    assert_eq!(
        refusal_of(r"(foo FILE:x\.rs)").hint,
        Some(miscased_hint(
            &both(r#""FILE:x\\\\\\.rs""#, r#""FILE:x\\.rs""#),
            "file"
        ))
    );
    // Without the lead, nothing of either reading is left.
    let h = refusal_of(r"message:a\.b foo").hint.unwrap();
    assert_eq!(
        hint_without_rewrite(&h),
        Some(
            "commit and diff search is not available on this server's tool set; otherwise drop \
             the term (compare_revisions lists the changes between two refs)"
        )
    );
}

/// L1 of R60: a miscased `select:` names the field without sending an
/// `/api/search` caller to a `select:` that endpoint refuses.
#[test]
fn a_miscased_select_is_not_sent_to_api_search() {
    let hint = refusal_of("Select:file foo").hint.unwrap();
    assert_eq!(
        hint,
        format!(
            "{}; field names are lower-case, and the field is `select:` where the call takes \
             it (search_code and explain_query; /api/search has no select:, so drop the term \
             there and use search_code's mode)",
            lead("\"Select:file\"")
        )
    );
}

/// R6's L4, in part: a field's long name in another case, with a value, is
/// refused with the lower-case spelling. It was a text search for
/// `Rev:main`.
#[test]
fn miscased_field_names_are_refused() {
    // Every long field name, from the parser's table.
    let long: Vec<&str> = field_names().filter(|f| f.len() > 1).collect();
    assert_eq!(
        long,
        [
            "content", "regex", "repo", "file", "lang", "case", "select", "rev", "revision"
        ]
    );
    for lower in &long {
        let cap = format!("{}{}", lower[..1].to_uppercase(), &lower[1..]);
        let upper = lower.to_uppercase();
        let mixed = format!("{}{}", &lower[..1], lower[1..].to_uppercase());
        for name in [&cap, &upper, &mixed] {
            for (q, text) in [
                (format!("{name}:x foo"), format!("{name}:x")),
                (format!("foo -{name}:x"), format!("{name}:x")),
                (format!("foo or {name}:x"), format!("{name}:x")),
                (format!("(foo {name}:x)"), format!("{name}:x")),
                (format!("{name}:\"a b\" foo"), format!("{name}:a b")),
            ] {
                let e = refusal_of(&q);
                assert_eq!(e.code.as_str(), "unsupported_query", "{q:?}");
                assert_eq!(
                    e.detail.as_deref(),
                    Some(format!("`{name}:` is not a field").as_str()),
                    "{q:?}"
                );
                // A negated term's rewrite keeps its `-` (backlog R60).
                let neg = if q.contains(" -") { "-" } else { "" };
                assert_eq!(
                    e.hint,
                    Some(miscased_hint(&lead(&format!("{neg}\"{text}\"")), lower)),
                    "{q:?}"
                );
            }
            // No value directly after one colon: text, as before.
            for (q, want) in [
                (format!("{name}::open"), format!("{name}::open/rs :: 0")),
                (
                    format!("{name}: foo"),
                    format!("{name}:/rs, foo/ri :: (0 & 1)"),
                ),
                (
                    format!("foo {name}:"),
                    format!("foo/ri, {name}:/rs :: (0 & 1)"),
                ),
                (
                    format!("(foo {name}:)"),
                    format!("foo/ri, {name}:/rs :: (0 & 1)"),
                ),
                (
                    format!("(x or {name}:)"),
                    format!("x/ri, {name}:/rs :: (0 | 1)"),
                ),
                (
                    format!("((x {name}:)) y"),
                    format!("x/ri, {name}:/rs, y/ri :: (0 & 1 & 2)"),
                ),
            ] {
                assert_eq!(show(&q), want, "{q:?}");
            }
        }
    }
    // The two hints in full, once each as text.
    assert_eq!(
        refusal_of("Rev:main foo").hint.as_deref(),
        Some(
            "to search for this text, write `\"Rev:main\"`; field names are lower-case, and the \
             field is `rev:` where the call takes it (search_code and explain_query; elsewhere \
             the refs are the call's own)"
        )
    );
    assert_eq!(
        refusal_of("Repo:x foo").hint.as_deref(),
        Some(
            "to search for this text, write `\"Repo:x\"`; field names are lower-case, so for \
             the field write `repo:`"
        )
    );
    // Still content, as before: quoted; a drive path after a one-letter
    // alias in upper case (backlog R40); a name that only contains a
    // field's.
    for (q, want) in [
        (r#""Rev:main" foo"#, "Rev:main/rs, foo/ri :: (0 & 1)"),
        (r#""Repo:x""#, "Repo:x/rs :: 0"),
        (r#"content:"File:x""#, "File:x/rs :: 0"),
        ("File::open", "File::open/rs :: 0"),
        ("Regex::new", "Regex::new/rs :: 0"),
        ("C:/Windows", "C:/Windows/rs :: 0"),
        ("R:/x F:/y L:/z", "R:/x/rs, F:/y/rs, L:/z/rs :: (0 & 1 & 2)"),
        ("MyRepo:x", "MyRepo:x/rs :: 0"),
        ("x.Rev:main", "x.Rev:main/rs :: 0"),
        ("Repos:x", "Repos:x/rs :: 0"),
        ("Makefile:12", "Makefile:12/rs :: 0"),
    ] {
        assert_eq!(show(q), want, "{q:?}");
    }
    // The lower-case spelling the hint gives is the field.
    assert_eq!(show("rev:main foo"), "foo/ri :: 0 rev=main");
}

/// The hint of a reserved name in another case (backlog R40, D74), after
/// its lead: the lower-case name is refused too, whatever its kind.
fn capitalised_hint(lead: &str, lower: &str) -> String {
    format!("{lead}; field names are lower-case, and `{lower}:` is not in the query subset either")
}

/// Backlog R40 (D74): every reserved name of more than one letter, from the
/// parser's one table, written with an upper-case letter and directly
/// followed by a value after one colon, is refused with the lower-case
/// hint and the rewrite of the caller's own term, whatever its kind; with a
/// second colon or no value it is text, also for the older names, whose
/// lower-case spelling is refused whatever follows. It was a text search.
#[test]
fn capitalised_reserved_names_are_refused() {
    let long: Vec<&str> = RESERVED
        .iter()
        .map(|(n, _)| *n)
        .filter(|n| n.len() > 1)
        .collect();
    for n in [
        "context", "author", "message", "type", "branch", "sym", "count",
    ] {
        assert!(long.contains(&n), "{n}");
    }
    let mut seen = 0;
    for name_in_table in &long {
        let lower = name_in_table.to_ascii_lowercase();
        let cap = format!("{}{}", lower[..1].to_uppercase(), &lower[1..]);
        let upper = lower.to_uppercase();
        let mixed = format!("{}{}", &lower[..1], lower[1..].to_uppercase());
        for name in [&cap, &upper, &mixed] {
            // Itself in the table (`patternType`): its own rule, above.
            if RESERVED.iter().any(|(n, _)| n == name) {
                continue;
            }
            seen += 1;
            for v in ["x", "diff", "file", "commit"] {
                for (q, text) in [
                    (format!("{name}:{v} foo"), format!("{name}:{v}")),
                    (format!("foo -{name}:{v}"), format!("{name}:{v}")),
                    (format!("foo or {name}:{v}"), format!("{name}:{v}")),
                    (format!("(foo {name}:{v})"), format!("{name}:{v}")),
                    (format!("foo ({name}:{v} or bar)"), format!("{name}:{v}")),
                    (format!("{name}:\"a b\" foo"), format!("{name}:a b")),
                    (format!("{name}:{v}:y foo"), format!("{name}:{v}:y")),
                ] {
                    let e = refusal_of(&q);
                    assert_eq!(e.code.as_str(), "unsupported_query", "{q:?}");
                    assert_eq!(
                        e.detail.as_deref(),
                        Some(format!("`{name}:` is not in the query subset").as_str()),
                        "{q:?}"
                    );
                    let neg = if q.contains(" -") { "-" } else { "" };
                    assert_eq!(
                        e.hint,
                        Some(capitalised_hint(&lead(&format!("{neg}\"{text}\"")), &lower)),
                        "{q:?}"
                    );
                }
            }
            // No value directly after one colon: text, also for the
            // names refused whatever follows in lower case. Quoted, and
            // behind a prefix: text.
            for (q, want) in [
                (format!("{name}::Kind"), format!("{name}::Kind/rs :: 0")),
                (
                    format!("{name}: foo"),
                    format!("{name}:/rs, foo/ri :: (0 & 1)"),
                ),
                (
                    format!("foo {name}:"),
                    format!("foo/ri, {name}:/rs :: (0 & 1)"),
                ),
                (
                    format!("(foo {name}:)"),
                    format!("foo/ri, {name}:/rs :: (0 & 1)"),
                ),
                (
                    format!("(x or {name}:)"),
                    format!("x/ri, {name}:/rs :: (0 | 1)"),
                ),
                (
                    format!("\"{name}:x\" foo"),
                    format!("{name}:x/rs, foo/ri :: (0 & 1)"),
                ),
                (format!("My{name}:x"), format!("My{name}:x/rs :: 0")),
                (format!("x.{name}:x"), format!("x.{name}:x/rs :: 0")),
            ] {
                assert_eq!(show(&q), want, "{q:?}");
            }
        }
    }
    assert!(seen > 3 * 15, "{seen}");
    // The hints in full, once each as text: the rewrite, the lower-case
    // name, and that it is refused too. `Type:file` gets this hint, not
    // the mode hint of `type:file`, which is the next step's.
    for (q, hint) in [
        (
            "Author:alice foo",
            "to search for this text, write `\"Author:alice\"`; field names are lower-case, and \
             `author:` is not in the query subset either",
        ),
        (
            "Type:diff foo",
            "to search for this text, write `\"Type:diff\"`; field names are lower-case, and \
             `type:` is not in the query subset either",
        ),
        (
            "Type:file foo",
            "to search for this text, write `\"Type:file\"`; field names are lower-case, and \
             `type:` is not in the query subset either",
        ),
        (
            "foo -Message:x",
            "to search for this text, write `-\"Message:x\"`; field names are lower-case, and \
             `message:` is not in the query subset either",
        ),
        (
            "PatternType:regexp foo",
            "to search for this text, write `\"PatternType:regexp\"`; field names are \
             lower-case, and `patterntype:` is not in the query subset either",
        ),
        (
            "Author:f(x) foo",
            "to search for this text, write `\"Author:f\\\\(x\\\\)\"`; field names are \
             lower-case, and `author:` is not in the query subset either",
        ),
    ] {
        assert_eq!(refusal_of(q).hint.as_deref(), Some(hint), "{q:?}");
    }
    assert_eq!(
        parse("Author:f(x) foo", LITERAL)
            .unwrap_err()
            .hint
            .as_deref(),
        Some(
            "to search for this text, write `\"Author:f(x)\"`; field names are lower-case, and \
             `author:` is not in the query subset either"
        )
    );
    // Without the lead the rest fits a `verify_claims` reason.
    assert_eq!(
        hint_without_rewrite(&refusal_of("Committer:x foo").hint.unwrap()),
        Some("field names are lower-case, and `committer:` is not in the query subset either")
    );
    // `patternType` is in the table: refused whatever follows, as before.
    assert_eq!(show("patternType: foo"), "ERR unsupported_query");
    // The `meta.` prefix in another case: refused as `meta.team:x` is.
    assert_eq!(
        refusal_of("Meta.team:x foo").hint.as_deref(),
        Some(
            "to search for this text, write `\"Meta\\\\.team:x\"`; field names are lower-case, \
             and `meta.*:` is not in the query subset either"
        )
    );
    assert_eq!(show("Meta.team::x"), "Meta.team::x/rs :: 0");
}

/// Backlog R40 (D74): every one-letter name of both tables, in upper case,
/// with a value directly after one colon, is refused: a field alias as a
/// miscased field ("for the field write `r:`"), a reserved alias as a
/// capitalised reserved name. The one narrowing of D74, made during
/// R40: a value that starts with `/` or `\` is a Windows drive path,
/// text (`C:/Windows`, `D:\data`). A second colon, a bare name and quotes
/// are text, as everywhere.
#[test]
fn upper_case_one_letter_names() {
    let fields: Vec<&str> = field_names().filter(|n| n.len() == 1).collect();
    let reserved: Vec<&str> = RESERVED
        .iter()
        .map(|(n, _)| *n)
        .filter(|n| n.len() == 1)
        .collect();
    assert_eq!(fields, ["c", "r", "f", "l"]);
    assert_eq!(reserved, ["b", "t", "m"]);
    for lower in fields.iter().chain(&reserved) {
        let n = lower.to_uppercase();
        let (detail, tail) = if fields.contains(lower) {
            (
                format!("`{n}:` is not a field"),
                format!("field names are lower-case, so for the field write `{lower}:`"),
            )
        } else {
            (
                format!("`{n}:` is not in the query subset"),
                format!(
                    "field names are lower-case, and `{lower}:` is not in the query subset either"
                ),
            )
        };
        for v in [
            "x", "255", "Clone", "new()", "diff", "Diff", "go", "C", "x:/y",
        ] {
            for (q, neg) in [
                (format!("{n}:{v} foo"), ""),
                (format!("foo -{n}:{v}"), "-"),
                (format!("(foo {n}:{v})"), ""),
                (format!("foo or {n}:{v}"), ""),
            ] {
                let e = parse(&q, LITERAL).unwrap_err();
                assert_eq!(e.code.as_str(), "unsupported_query", "{q:?}");
                assert_eq!(e.detail.as_deref(), Some(detail.as_str()), "{q:?}");
                assert_eq!(
                    e.hint,
                    Some(format!("{}; {tail}", lead(&format!("{neg}\"{n}:{v}\"")))),
                    "{q:?}"
                );
                assert_eq!(refusal_of(&q).code.as_str(), "unsupported_query", "{q:?}");
            }
        }
        // Text: a drive path, a second colon, a bare name, quotes, a prefix.
        for (q, want) in [
            (format!("{n}:/Windows"), format!("{n}:/Windows/rs :: 0")),
            (format!("{n}:/"), format!("{n}://rs :: 0")),
            (format!("{n}::x"), format!("{n}::x/rs :: 0")),
            (format!("{n}: foo"), format!("{n}:/rs, foo/ri :: (0 & 1)")),
            (format!("(foo {n}:)"), format!("foo/ri, {n}:/rs :: (0 & 1)")),
            (format!("\"{n}:x\""), format!("{n}:x/rs :: 0")),
            (format!("x{n}:x"), format!("x{n}:x/rs :: 0")),
        ] {
            assert_eq!(show(&q), want, "{q:?}");
        }
        // A drive path with `\` (literal mode: `\U` is no regex escape).
        let t = format!(r"{n}:\Users\x");
        assert_eq!(show_with(&t, LITERAL), format!("{t}/ls :: 0"), "{t:?}");
    }
    // In regex mode too; and a drive path in quotes. `\` before a letter
    // or a `$` is a path (`\d` cannot be told from `\data`, so `R:\d+`
    // stays text: a known cost); `C:\` alone is a path.
    for (q, want) in [
        ("C:/Windows", "C:/Windows/rs :: 0"),
        (r"D:\data", r"D:\data/rs :: 0"),
        (r"R:\d+", r"R:\d+/rs :: 0"),
        ("C:\"/x y\"", "C:/x y/rs :: 0"),
        ("F:/src/", "F:/src//rs :: 0"),
    ] {
        assert_eq!(show(q), want, "{q:?}");
    }
    for q in [r"C:\Users", r"C:\$Recycle.Bin", r"C:\", r"C:\Users\x"] {
        assert_eq!(show_with(q, LITERAL), format!("{q}/ls :: 0"), "{q:?}");
    }
    // `\` before regex punctuation (`.()[]{}*+?|^`): a regex, refused, for
    // every letter, in both modes; `C:\.config` too (a known cost).
    for n in fields.iter().chain(&reserved).map(|l| l.to_uppercase()) {
        for p in ['.', '(', ')', '[', ']', '{', '}', '*', '+', '?', '|', '^'] {
            let q = format!(r"{n}:\{p}x foo");
            for d in [LITERAL, Defaults::default()] {
                let e = parse(&q, d).unwrap_err();
                assert_eq!(e.code.as_str(), "unsupported_query", "{q:?}");
            }
        }
    }
    for (q, detail) in [
        (r"F:\.go$ foo", "`F:` is not a field"),
        (r"R:\(x\) foo", "`R:` is not a field"),
        (r"C:\.config foo", "`C:` is not a field"),
        (r"M:\[x foo", "`M:` is not in the query subset"),
    ] {
        assert_eq!(refusal_of(q).detail.as_deref(), Some(detail), "{q:?}");
    }
    assert_eq!(
        parse(r"F:\.go$ foo", LITERAL).unwrap_err().hint.as_deref(),
        Some(
            "to search for this text, write `\"F:\\\\.go$\"`; field names are lower-case, so for \
             the field write `f:`"
        )
    );
    // The narrowing is one-letter only: a long name before `/` or `\` is
    // refused.
    for q in [
        "Author:/x foo",
        "Rev:/x foo",
        r"PatternType:\x foo",
        r"REPO:\x foo",
    ] {
        assert_eq!(show_with(q, LITERAL), "ERR unsupported_query", "{q:?}");
    }
    // An upper-case letter in neither table is text, whatever follows.
    for c in 'A'..='Z' {
        let n = c.to_string();
        if fields
            .iter()
            .chain(&reserved)
            .any(|l| l.to_uppercase() == n)
        {
            continue;
        }
        for v in ["x", "foo", "1", "5", "new()"] {
            let t = format!("{n}:{v}");
            assert_eq!(show(&t), format!("{t}/rs :: 0"), "{t:?}");
        }
        let t = format!(r"{n}:\x");
        assert_eq!(show_with(&t, LITERAL), format!("{t}/ls :: 0"), "{t:?}");
    }
    // The exact hints of the review's cases.
    for (q, detail, hint) in [
        (
            "R:myrepo foo",
            "`R:` is not a field",
            "to search for this text, write `\"R:myrepo\"`; field names are lower-case, so for \
             the field write `r:`",
        ),
        (
            "M:new() foo",
            "`M:` is not in the query subset",
            "to search for this text, write `\"M:new\\\\(\\\\)\"`; field names are lower-case, \
             and `m:` is not in the query subset either",
        ),
        (
            "T:Clone foo",
            "`T:` is not in the query subset",
            "to search for this text, write `\"T:Clone\"`; field names are lower-case, and `t:` \
             is not in the query subset either",
        ),
        (
            "L:C foo",
            "`L:` is not a field",
            "to search for this text, write `\"L:C\"`; field names are lower-case, so for the \
             field write `l:`",
        ),
        (
            "C:x foo",
            "`C:` is not a field",
            "to search for this text, write `\"C:x\"`; field names are lower-case, so for the \
             field write `c:`",
        ),
    ] {
        let e = refusal_of(q);
        assert_eq!(e.detail.as_deref(), Some(detail), "{q:?}");
        assert_eq!(e.hint.as_deref(), Some(hint), "{q:?}");
    }
    // The lower-case spellings: the field, and the refusal.
    assert_eq!(show("l:go foo"), "foo/ri :: 0");
    assert_eq!(show("t:diff foo"), "ERR unsupported_query");
}

/// R6's L3: `repo:name@rev` is found by an `@` outside a character class,
/// so the regex-shaped Sourcegraph form is refused as the plain one is,
/// and `[@]` stays the way to match a repo id that contains `@`.
#[test]
fn repo_at_rev_is_found_outside_character_classes() {
    let hint = "name the revision apart from repo: (search_code takes a `rev:` term or the refs \
                parameter); to match a repo id that contains `@`, write it as `[@]`";
    for v in [
        "alpha@main",
        "^host/[a-z]+/x$@v1",
        "^host/[a-z]+/x$@refs/heads/main",
        "host/[a-z]+/x@v1",
        "^github\\.com/org/[^/]+$@main:dev",
        "[a-z]+@v1",
        "[@]x@v1",
        "a[]]b@v1",
        "a[^]]b@v1",
        "a\\[b@v1",
        "[[:alpha:]]+@v1",
        "x[a&&[^b]]@v1",
        "x\\@v1",
    ] {
        for q in [
            format!("repo:{v} foo"),
            format!("foo -r:\"{}\"", v.replace('\\', "\\\\")),
        ] {
            let e = match parse(&q, Defaults::default()) {
                Err(e) => e,
                Ok(_) => panic!("{q:?} parsed"),
            };
            assert_eq!(e.code.as_str(), "unsupported_query", "{q:?}");
            assert_eq!(
                e.detail.as_deref(),
                Some(format!("`repo:{v}` names a revision").as_str()),
                "{q:?}"
            );
            assert_eq!(e.hint.as_deref(), Some(hint), "{q:?}");
        }
    }
    // Accepted: every `@` is in a class, or has nothing on one side. Each
    // is a regex that matches the first id and not the second.
    for (v, yes, no) in [
        ("team[@]host/web", "team@host/web", "team-host/web"),
        ("^team[@]host/[a-z]+$", "team@host/web", "team@host/Web1"),
        ("(?-i)^team[@]host/web$", "team@host/web", "xteam@host/web"),
        ("^[a-z]+[@][a-z]+/web$", "team@host/web", "team@host/api"),
        ("x[@:]y", "x@y", "x-y"),
        ("x[^@]y", "x-y", "x@y"),
        ("x[]@]y", "x@y", "x-y"),
        ("x[^]@]y", "x-y", "x@y"),
        ("x[\\]@]y", "x@y", "x-y"),
        ("x[a\\]@]y", "x@y", "x-y"),
        ("x[[:alpha:]@]y", "x@y", "x-y"),
        ("x[a-z&&[^@]]y", "xay", "x@y"),
        ("x\\[[@]y", "x[@y", "x@y"),
        ("@org/web", "@org/web", "org/web"),
        ("team@", "team@host", "teamhost"),
    ] {
        let q = format!("case:yes repo:{v} foo");
        let p = parse(&q, Defaults::default()).unwrap_or_else(|e| panic!("{q:?}: {e:?}"));
        assert!(p.program.repo_may_pass(yes), "{q:?} on {yes:?}");
        assert!(!p.program.repo_may_pass(no), "{q:?} on {no:?}");
    }
    // The web UI's scope prefix (`web/browse.rs` `scope_prefix`) for ids
    // with an `@`, and with a `[` that `regex::escape` writes as `\[`.
    for id in ["team@host/web", "r@refs/heads/x", "a[b@c]d", "a]@b"] {
        let q = format!(
            "repo:\"(?-i)^{}$\" foo",
            regex::escape(id).replace('@', "[@]").replace('\\', "\\\\")
        );
        let p = parse(&q, Defaults::default()).unwrap_or_else(|e| panic!("{q:?}: {e:?}"));
        assert!(p.program.repo_may_pass(id), "{q:?}");
        assert!(!p.program.repo_may_pass(&format!("{id}x")), "{q:?}");
    }
    // Verbose mode (`(?x)`), where a hand-written class reader and the
    // regex parser disagree (the review's two inputs). The rule reads the
    // value as the regex parser does.
    // `[ ]@]` is the class of `]` and `@`: spaces are skipped in it.
    let p = parse(
        r#"case:yes repo:"(?x)team[ ]@]host" foo"#,
        Defaults::default(),
    )
    .unwrap();
    assert!(p.program.repo_may_pass("team@host"));
    assert!(p.program.repo_may_pass("team]host"));
    assert!(!p.program.repo_may_pass("team-host"));
    // `#[@v1` is a comment: the regex is `web`, and no `@` is in it.
    let p = parse("case:yes repo:(?x)web#[@v1 foo", Defaults::default()).unwrap();
    assert!(p.program.repo_may_pass("h/web"));
    assert!(!p.program.repo_may_pass("h/api"));
    // After the comment's line the `@` is a literal outside any class.
    let e = refusal_of("repo:\"(?x)web#[\n@v1\" foo");
    assert_eq!(
        e.detail.as_deref(),
        Some("`repo:(?x)web#[\n@v1` names a revision")
    );
    assert_eq!(e.hint.as_deref(), Some(hint));
    // Without the flag `#` is a literal and `[@v1` an unclosed class: not
    // a regex, so read by hand, and an error either way.
    assert_eq!(show("repo:web#[@v1 foo"), "ERR invalid_query");
    // Only the first `@` outside a class is looked at, as before: with
    // nothing before it the value is a regex for a literal id.
    let p = parse("case:yes repo:@scope/pkg@v2 foo", Defaults::default()).unwrap();
    assert!(p.program.repo_may_pass("@scope/pkg@v2"));
    assert!(!p.program.repo_may_pass("@scope/pkg"));
}

#[test]
fn history_queries_keep_repository_and_ref_selectors() {
    let q = r#"type:commit author:"Alice Smith" after:2024-01-01 case:yes (repo:one or repo:two) rev:main"#;
    let super::QueryPlan::History(q) =
        super::parse_with_history(q, Default::default(), None).unwrap()
    else {
        panic!("expected history");
    };
    assert_eq!(q.mode, super::HistoryMode::Commits);
    assert_eq!(q.author.as_deref(), Some("Alice Smith"));
    assert_eq!(q.after.as_deref(), Some("2024-01-01"));
    assert!(q.case_sensitive);
    assert_eq!(q.rev.unwrap(), ["main"]);
    assert_eq!(q.filters.len(), 1);
    assert!(q.filters[0].matches("two", ""));
    assert!(!q.filters[0].matches("three", ""));
}

#[test]
fn metadata_terms_are_scoped_to_history() {
    for q in ["type:commit author:alice", "author:alice type:commit"] {
        assert!(super::parse(q, Default::default()).is_err());
        assert!(super::parse_with_history(q, Default::default(), None).is_ok());
    }
    for q in [
        "author:alice",
        "type:commit -author:alice",
        "x or type:commit",
        "type:commit select:repo",
        "type:commit lang:rust",
    ] {
        assert!(
            super::parse_with_history(q, Default::default(), None).is_err(),
            "{q}"
        );
    }
    for q in [r#""type:commit""#, "message::Kind"] {
        assert!(matches!(
            super::parse_with_history(q, Default::default(), None),
            Ok(super::QueryPlan::Content(_))
        ));
    }
}

/// S-L2 (history S5 review): a history filter without a history mode names
/// only `type:commit`; `type:diff` is always refused while history content
/// search is off, so naming it would lead to a second refusal.
#[test]
fn history_filter_without_mode_hints_only_type_commit() {
    for q in [
        "author:alice foo",
        "before:2024-01-01 foo",
        "after:2024-01-01 x",
    ] {
        let e = super::parse_with_history(q, Default::default(), None).unwrap_err();
        let j = e.to_json();
        let hint = j["error"]["hint"].as_str().unwrap();
        assert_eq!(hint, super::HISTORY_MODE_HINT, "{q}");
        assert!(!hint.contains("type:diff"), "{q}: {hint}");
    }
}
