//! Seeded property tests for the D8 query-string parser (`qs::parse`).
//!
//! The parser calls `canon` for `rev:` values only (D63: each is a `refs`
//! entry, checked by `canon::ref_arg` or `canon::ref_glob`, which
//! `fuzz_canon.rs` covers); its `repo:`/`file:` values are regexes, not
//! canonical arguments. What is tested here:
//!
//! - **Totality**: any input returns promptly, with a documented error code
//!   and the same answer twice.
//! - **Semantics**: a generated boolean query, rendered with random
//!   whitespace, quoting and redundant parentheses, compiles to a formula
//!   equivalent to the generator's own tree under every assignment.
//! - **Metamorphic**: whitespace and quoting variants compile identically.
//! - **No dropped constraint**: every term of a conjunction ends up as an
//!   atom or a filter, and appending a `file:`/`repo:` term adds exactly
//!   one filter group (a silently dropped filter would widen results).
//! - **No second chance**: reserved Zoekt/Sourcegraph field names, a field
//!   name or a reserved name in another case (backlog R40) and
//!   `repo:name@rev` always fail with
//!   `unsupported_query`, wherever they appear; in quotes each is text.
//! - **`rev:` placement** (D63): well-placed `rev:` terms come back as the
//!   `refs` list in order (positive entries, then negated globs) and leave
//!   the program unchanged; a `rev:` term anywhere else is refused, never
//!   dropped.
//!
//! `LANTERNFISH_FUZZ_CASES` (default 100000 per property; the semantic,
//! metamorphic and conjunct properties run 1/2, 1/8 and 1/4 of that, as they
//! compile several programs per case) and
//! `LANTERNFISH_FUZZ_SEED` control the run; a failure prints both.

#[path = "support/fuzz.rs"]
mod fuzz;

use std::time::Instant;

use fuzz::{Rand, adversarial, mutate, run, run_div};
use lanternfish_server::error::ErrorCode;
use lanternfish_server::qs::{self, Defaults, MAX_DEPTH, MAX_QUERY_BYTES};
use rand::Rng;

const WORDS: &[&str] = &["foo", "bar", "baz", "qux1", "Quux"];

fn defaults(rng: &mut Rand) -> Defaults {
    Defaults {
        regex: rng.random_range(0..4) != 0,
        case_sensitive: [None, Some(true), Some(false)][rng.random_range(0..3)],
    }
}

fn dbg(r: &Result<qs::Parsed, lanternfish_server::error::ToolError>) -> String {
    match r {
        Ok(p) => format!("OK {:?} {:?} {:?}", p.program, p.select, p.rev),
        Err(e) => format!("ERR {e:?}"),
    }
}

// ------------------------------------------------------------ totality

const QFRAGS: &[&str] = &[
    "(",
    ")",
    "(",
    ")",
    "\"",
    "\\",
    "-",
    "--",
    " ",
    "  ",
    "\t",
    "\n",
    "or",
    "OR",
    "AND",
    "and",
    "NOT",
    "or ",
    " or ",
    "foo",
    "bar",
    "std::vec",
    "a:b",
    "file:",
    "f:",
    "repo:",
    "r:",
    "lang:",
    "l:",
    "c:",
    "content:",
    "regex:",
    "case:",
    "case:yes",
    "case:no",
    "case:auto",
    "select:",
    "select:repo",
    "select:file",
    "b:",
    "branch:",
    "rev:",
    "rev:main",
    "rev:!heads/x/*",
    "revision:tags/*",
    "rev:*",
    "rev:a:b",
    "repo:a@b",
    "repo:^[a-z]+$@b",
    "repo:[@]",
    "context:",
    "author:",
    "before:",
    "message:",
    "m:",
    "type:diff",
    "Rev:",
    "Rev:main",
    "Repo:",
    "File::",
    "type:",
    "sym:",
    "archived:",
    "meta.x:",
    "file:has.owner(x)",
    "repo:has.topic(x)",
    "lang:go",
    "lang:nope",
    "*",
    "+",
    "?",
    "[",
    "]",
    ".*",
    "(?i)",
    "(?=x)",
    "\\1",
    "\\",
    "\"a b\"",
    "\"",
    "'",
    "\u{e9}",
    "\u{200b}",
    "\u{ff08}",
    "\0",
    "-(",
    "-\"",
];

fn query_input(rng: &mut Rand) -> String {
    match rng.random_range(0..30) {
        0 => return "(".repeat(rng.random_range(1..400)),
        1 => {
            return format!(
                "{}foo{}",
                "(".repeat(MAX_DEPTH + rng.random_range(0..3)),
                ")".repeat(MAX_DEPTH + 2)
            );
        }
        2 => return "foo ".repeat(rng.random_range(40..200)),
        3 => return "-".repeat(rng.random_range(1..300)),
        4 => return "\\".repeat(rng.random_range(1..300)),
        5 => return "\"".repeat(rng.random_range(1..300)),
        6 => return "x".repeat(MAX_QUERY_BYTES + rng.random_range(0..3)),
        7 => return format!("(foo or {})", "(bar or ".repeat(rng.random_range(1..30))),
        8 => return adversarial(rng),
        _ => {}
    }
    (0..rng.random_range(1..14))
        .map(|_| QFRAGS[rng.random_range(0..QFRAGS.len())])
        .collect()
}

#[test]
fn parse_is_total_deterministic_and_uniform() {
    let allowed = [
        ErrorCode::InvalidQuery,
        ErrorCode::UnsupportedQuery,
        ErrorCode::RegexTooComplex,
        ErrorCode::UnsupportedRegex,
        // A `rev:` value that fails the ref rules (D63).
        ErrorCode::InvalidRef,
    ];
    let mut ok = 0usize;
    let mut n = 0usize;
    run("qs_total", |rng, i| {
        let base = query_input(rng);
        let s = if rng.random_range(0..3) == 0 {
            mutate(rng, &base)
        } else {
            base
        };
        let d = defaults(rng);
        let t = Instant::now();
        let r = qs::parse(&s, d);
        let dt = t.elapsed();
        assert!(
            dt.as_millis() < 3000,
            "case {i}: {dt:?} on {:?}",
            &s[..s.len().min(200)]
        );
        let again = qs::parse(&s, d);
        assert_eq!(dbg(&r), dbg(&again), "nondeterministic case {i}: {s:?}");
        n += 1;
        match &r {
            Ok(p) => {
                ok += 1;
                let atoms = p.program.atoms();
                assert!(!atoms.is_empty() && atoms.len() <= 64, "case {i}: {s:?}");
                assert!(
                    (0..atoms.len()).any(|k| p.program.is_positive(k)),
                    "no positive atom {s:?}"
                );
            }
            Err(e) => {
                assert!(allowed.contains(&e.code), "case {i}: {:?} on {s:?}", e.code);
                assert!(
                    e.detail.is_some() || e.hint.is_some() || e.code != ErrorCode::InvalidQuery,
                    "bare error on {s:?}"
                );
            }
        }
    });
    assert!(ok * 50 > n, "generator almost never parses: {ok}/{n}");
}

// ------------------------------------------------------------ semantics

#[derive(Debug, Clone)]
enum E {
    W(usize),
    Not(Box<E>),
    And(Vec<E>),
    Or(Vec<E>),
}

fn gen_e(rng: &mut Rand, depth: usize, budget: &mut usize) -> E {
    *budget = budget.saturating_sub(1);
    let leaf = depth >= 3 || *budget == 0 || rng.random_range(0..3) == 0;
    if leaf {
        let w = E::W(rng.random_range(0..WORDS.len()));
        return if rng.random_range(0..4) == 0 {
            E::Not(Box::new(w))
        } else {
            w
        };
    }
    match rng.random_range(0..4) {
        0 => E::Not(Box::new(gen_e(rng, depth + 1, budget))),
        1 | 2 => E::And(
            (0..rng.random_range(2..4))
                .map(|_| gen_e(rng, depth + 1, budget))
                .collect(),
        ),
        _ => E::Or(
            (0..rng.random_range(2..4))
                .map(|_| gen_e(rng, depth + 1, budget))
                .collect(),
        ),
    }
}

fn eval(e: &E, a: &[bool]) -> bool {
    match e {
        E::W(i) => a[*i],
        E::Not(x) => !eval(x, a),
        E::And(xs) => xs.iter().all(|x| eval(x, a)),
        E::Or(xs) => xs.iter().any(|x| eval(x, a)),
    }
}

fn ws(rng: &mut Rand, plain: bool) -> &'static str {
    if plain {
        return " ";
    }
    [" ", "  ", "\t", "\n", " \t ", "\u{a0}"][rng.random_range(0..6)]
}

/// Render with the given style. `ctx`: 0 = top/or-branch, 1 = and-operand,
/// 2 = under `not`. `plain` fixes single spaces, no quotes, no extra
/// parentheses (the canonical spelling).
fn render(rng: &mut Rand, e: &E, ctx: u8, plain: bool) -> String {
    let wrap = |s: String| format!("({s})");
    let extra = !plain && rng.random_range(0..6) == 0;
    let s = match e {
        E::W(i) => {
            let w = WORDS[*i];
            if !plain && rng.random_range(0..4) == 0 {
                let f = ["", "c:", "content:"][rng.random_range(0..3)];
                format!("{f}\"{w}\"")
            } else {
                w.to_string()
            }
        }
        E::Not(x) => {
            let inner = render(rng, x, 2, plain);
            let inner = if matches!(**x, E::W(_)) {
                inner
            } else {
                wrap(inner)
            };
            return format!("-{inner}");
        }
        E::And(xs) => {
            let parts: Vec<String> = xs.iter().map(|x| render(rng, x, 1, plain)).collect();
            let mut out = String::new();
            for (k, p) in parts.iter().enumerate() {
                if k > 0 {
                    out.push_str(ws(rng, plain));
                }
                out.push_str(p);
            }
            // An And under an And or a negation is always parenthesised.
            if ctx >= 1 { wrap(out) } else { out }
        }
        E::Or(xs) => {
            let parts: Vec<String> = xs.iter().map(|x| render(rng, x, 0, plain)).collect();
            let sep = format!("{}or{}", ws(rng, plain), ws(rng, plain));
            let out = parts.join(&sep);
            if ctx >= 1 { wrap(out) } else { out }
        }
    };
    if extra && !matches!(e, E::Not(_)) {
        wrap(s)
    } else {
        s
    }
}

fn top(rng: &mut Rand) -> E {
    // Every OR branch carries a positive bare word, so the query is valid.
    let branch = |rng: &mut Rand| {
        let mut budget = 8;
        E::And(vec![
            E::W(rng.random_range(0..WORDS.len())),
            gen_e(rng, 1, &mut budget),
        ])
    };
    if rng.random_range(0..3) == 0 {
        E::Or(vec![branch(rng), branch(rng)])
    } else {
        branch(rng)
    }
}

fn lead_trail(rng: &mut Rand, s: String) -> String {
    let (a, b) = (ws(rng, false), ws(rng, false));
    format!("{a}{s}{b}")
}

#[test]
fn compiled_formula_is_equivalent_to_the_generated_query() {
    run_div("qs_semantics", 2, |rng, i| {
        let e = top(rng);
        let r = render(rng, &e, 0, false);
        let s = lead_trail(rng, r);
        let d = defaults(rng);
        let p = qs::parse(&s, d).unwrap_or_else(|x| panic!("case {i}: {s:?} {x:?} from {e:?}"));
        let atoms = p.program.atoms();
        // Atom -> word index.
        let idx: Vec<usize> = atoms
            .iter()
            .map(|q| {
                WORDS
                    .iter()
                    .position(|w| *w == q.pattern)
                    .expect("atom is a word")
            })
            .collect();
        // Every word occurrence became one atom: no term dropped or added.
        fn count(e: &E) -> usize {
            match e {
                E::W(_) => 1,
                E::Not(x) => count(x),
                E::And(xs) | E::Or(xs) => xs.iter().map(count).sum(),
            }
        }
        assert_eq!(atoms.len(), count(&e), "case {i}: {s:?}");
        for mask in 0..(1u32 << WORDS.len()) {
            let a: Vec<bool> = (0..WORDS.len()).map(|k| mask >> k & 1 == 1).collect();
            let truth: Vec<bool> = idx.iter().map(|k| a[*k]).collect();
            assert_eq!(
                p.program.eval(&truth),
                eval(&e, &a),
                "case {i}: {s:?} mask {mask:b} from {e:?}"
            );
        }
    });
}

#[test]
fn whitespace_quoting_and_grouping_variants_compile_identically() {
    run_div("qs_metamorphic", 8, |rng, i| {
        let e = top(rng);
        let d = defaults(rng);
        let plain = render(rng, &e, 0, true);
        let a = qs::parse(&plain, d);
        assert!(a.is_ok(), "case {i}: canonical {plain:?}");
        for _ in 0..3 {
            let r = render(rng, &e, 0, false);
            let v = lead_trail(rng, r);
            let b = qs::parse(&v, d);
            let pa = a.as_ref().unwrap();
            let pb = b
                .as_ref()
                .unwrap_or_else(|x| panic!("case {i}: {v:?} {x:?}"));
            let pat = |p: &qs::Parsed| {
                p.program
                    .atoms()
                    .iter()
                    .map(|q| q.pattern.clone())
                    .collect::<Vec<_>>()
            };
            assert_eq!(pat(pa), pat(pb), "case {i}: {plain:?} vs {v:?}");
            assert_eq!(pa.select, pb.select);
        }
        // Exact equality for a pure whitespace change.
        let spaced = plain.replace(' ', "  ").replace(" or ", "\tor\n");
        let c = qs::parse(&spaced, d);
        assert_eq!(dbg(&a), dbg(&c), "case {i}: {plain:?} vs {spaced:?}");
    });
}

// ---------------------------------------------- no constraint is dropped

fn conj_word(rng: &mut Rand) -> (String, bool) {
    // (text, is_negated)
    let w = WORDS[rng.random_range(0..WORDS.len())];
    match rng.random_range(0..4) {
        0 => (format!("-{w}"), true),
        1 => (format!("\"{w}\""), false),
        _ => (w.to_string(), false),
    }
}

const FILTERS: &[&str] = &[
    "file:x\\.rs",
    "-file:test",
    "repo:acme/web",
    "-repo:old",
    "f:\\.go$",
    "r:^a",
    "lang:go",
    "-lang:go",
    "(file:a or file:b)",
    "-(repo:a or repo:b)",
];

#[test]
fn every_conjunct_becomes_an_atom_or_a_filter() {
    run_div("qs_conjuncts", 4, |rng, i| {
        let mut parts: Vec<String> = Vec::new();
        let mut contents = 0usize;
        let mut filters = 0usize;
        let (w, _) = {
            let w = WORDS[rng.random_range(0..WORDS.len())];
            (w.to_string(), false)
        };
        parts.push(w);
        contents += 1;
        for _ in 0..rng.random_range(0..6) {
            if rng.random_range(0..3) == 0 {
                parts.push(FILTERS[rng.random_range(0..FILTERS.len())].to_string());
                filters += 1;
            } else {
                parts.push(conj_word(rng).0);
                contents += 1;
            }
        }
        // Shuffle so filters sit anywhere.
        for k in (1..parts.len()).rev() {
            parts.swap(k, rng.random_range(0..=k));
        }
        let q = parts.join(" ");
        let d = defaults(rng);
        let p = qs::parse(&q, d).unwrap_or_else(|x| panic!("case {i}: {q:?} {x:?}"));
        assert_eq!(p.program.atoms().len(), contents, "case {i}: {q:?}");
        assert_eq!(p.program.filters().len(), filters, "case {i}: {q:?}");
        // Appending one more filter adds exactly one group.
        let f = FILTERS[rng.random_range(0..FILTERS.len())];
        let q2 = format!("{q} {f}");
        let p2 = qs::parse(&q2, d).unwrap_or_else(|x| panic!("case {i}: {q2:?} {x:?}"));
        assert_eq!(p2.program.filters().len(), filters + 1, "case {i}: {q2:?}");
        assert_eq!(p2.program.atoms().len(), contents, "case {i}: {q2:?}");
        // Prepending works the same.
        let q3 = format!("{f} {q}");
        let p3 = qs::parse(&q3, d).unwrap_or_else(|x| panic!("case {i}: {q3:?} {x:?}"));
        assert_eq!(p3.program.filters().len(), filters + 1, "case {i}: {q3:?}");
    });
}

/// A field's long name in another case, from the parser's field table.
fn miscased(rng: &mut Rand) -> String {
    let long: Vec<&str> = qs::field_names().filter(|f| f.len() > 1).collect();
    let f = long[rng.random_range(0..long.len())];
    match rng.random_range(0..3) {
        0 => f.to_uppercase(),
        1 => format!("{}{}", f[..1].to_uppercase(), &f[1..]),
        _ => format!("{}{}", &f[..1], f[1..].to_uppercase()),
    }
}

/// A reserved name of more than one letter, from the parser's one table,
/// in another case with at least one upper-case letter, and never itself an
/// entry of the table (backlog R40); with its lower-case spelling.
fn capitalised(rng: &mut Rand) -> (String, String) {
    let long: Vec<&str> = qs::RESERVED
        .iter()
        .map(|(n, _)| *n)
        .filter(|n| n.len() > 1)
        .collect();
    loop {
        let lower = long[rng.random_range(0..long.len())].to_ascii_lowercase();
        // Each letter upper-case with probability one half.
        let name: String = lower
            .chars()
            .map(|c| {
                if rng.random_range(0..2) == 0 {
                    c.to_ascii_uppercase()
                } else {
                    c
                }
            })
            .collect();
        if name.bytes().any(|b| b.is_ascii_uppercase())
            && !qs::RESERVED.iter().any(|(n, _)| *n == name)
        {
            return (name, lower);
        }
    }
}

/// A one-letter name of the field table or of `qs::RESERVED`, in lower
/// case, and whether it is a field.
fn one_letter(rng: &mut Rand) -> (&'static str, bool) {
    let all: Vec<(&'static str, bool)> = qs::field_names()
        .map(|n| (n, true))
        .chain(qs::RESERVED.iter().map(|(n, _)| (*n, false)))
        .filter(|(n, _)| n.len() == 1)
        .collect();
    all[rng.random_range(0..all.len())]
}

/// A value a reserved term may carry, as written and as the lexer reads it
/// (the text a refusal's rewrite searches for). `type:` is refused with any
/// of them. The first [`PLAIN_RVALUES`] are plain words, which also make a
/// valid regex behind a prefix; the rest carry regex metacharacters and
/// quotes (backlog R60), whose rewrite must escape them in regex mode.
const RVALUES: &[(&str, &str)] = &[
    ("x", "x"),
    ("main", "main"),
    ("diff", "diff"),
    ("commit", "commit"),
    ("file", "file"),
    ("2024-01-01", "2024-01-01"),
    ("a:b", "a:b"),
    ("=y", "=y"),
    // R40: a language name (`L:go` is refused).
    ("go", "go"),
    // R40: a drive path after a one-letter alias is text.
    ("/x", "/x"),
    // R60.
    ("content-['']", "content-['']"),
    ("f(x)", "f(x)"),
    ("(a", "(a"),
    ("x)", "x)"),
    ("[x", "[x"),
    ("x]", "x]"),
    ("a.b", "a.b"),
    ("a*", "a*"),
    ("a+b", "a+b"),
    ("a?", "a?"),
    ("{2}", "{2}"),
    ("a{1,2}", "a{1,2}"),
    ("a|b", "a|b"),
    ("^a$", "^a$"),
    (r"a\b", r"a\b"),
    (r"\.", r"\."),
    (r"a\(b", r"a\(b"),
    ("a#b&c~d", "a#b&c~d"),
    ("'q'", "'q'"),
    // Quotes: the lexer drops them and joins the parts.
    ("\"a b\"", "a b"),
    ("\"(x\"", "(x"),
    ("a\"[x\"", "a[x"),
    ("\"q\\\"t\"", "q\"t"),
    ("\"a\\\\.b\"", r"a\.b"),
    (r#"a\"b"#, r#"a\"b"#),
];

/// How many of [`RVALUES`] are plain words.
const PLAIN_RVALUES: usize = 10;

#[test]
fn reserved_fields_never_parse_in_any_position() {
    // What is refused besides the names of `qs::RESERVED`.
    const OTHER: &[&str] = &[
        "meta.team:x",
        "file:has.owner(x)",
        "file:contains.content(x)",
        "repo:has.topic(x)",
        "repo:contains.file(x)",
        // `repo:name@rev`, plain and regex-shaped.
        "repo:a@b",
        "repo:^h/[a-z]+/x$@v1",
        "r:h/[^/]+@main",
    ];
    run("qs_reserved", |rng, i| {
        let r = match rng.random_range(0..7) {
            0 => OTHER[rng.random_range(0..OTHER.len())].to_string(),
            1 => format!("{}:{}", miscased(rng), RVALUES[rng.random_range(0..3)].0),
            // Backlog R40: a reserved name in another case, any value.
            2 => format!(
                "{}:{}",
                capitalised(rng).0,
                RVALUES[rng.random_range(0..RVALUES.len())].0
            ),
            // Every reserved name, from the parser's one table.
            _ => {
                let (name, _) = qs::RESERVED[rng.random_range(0..qs::RESERVED.len())];
                format!("{name}:{}", RVALUES[rng.random_range(0..RVALUES.len())].0)
            }
        };
        let w = WORDS[rng.random_range(0..WORDS.len())];
        let q = match rng.random_range(0..6) {
            0 => format!("{w} {r}"),
            1 => format!("{r} {w}"),
            2 => format!("-{r} {w}"),
            3 => format!("{w} or {r}"),
            4 => format!("({w} {r})"),
            _ => format!("{w} ({r} or {w})"),
        };
        let e = qs::parse(&q, defaults(rng)).expect_err(&format!("case {i}: {q:?} parsed"));
        assert_eq!(e.code, ErrorCode::UnsupportedQuery, "case {i}: {q:?}");
        assert!(e.hint.is_some(), "no rewrite for {q:?}");
    });
}

/// The model of the reserved names, over the parser's own table: a term
/// that starts with a reserved name, one colon and a value is refused, and
/// the same text behind any prefix is one content atom. For the R31 names
/// (search contexts, commit search) a second colon or a missing value is
/// content too, and the refusal's hint leads with a rewrite that searches
/// for exactly the term's text in the request's mode (backlog R60): in
/// regex mode its one atom's pattern is `regex::escape` of the text and
/// compiles (the parse checks it, as every atom is checked), in literal
/// mode it is the text; a negated term's rewrite keeps the `-`.
#[test]
fn a_reserved_name_is_refused_only_at_a_terms_start_with_a_value() {
    const PREFIXES: &[&str] = &["x", "X", "my_", "a.", "sub", "0", "::", "li:", "/", "."];
    run_div("qs_reserved_model", 2, |rng, i| {
        let (name, kind) = qs::RESERVED[rng.random_range(0..qs::RESERVED.len())];
        let vi = rng.random_range(0..RVALUES.len());
        let (v, vtext) = RVALUES[vi];
        let w = WORDS[rng.random_range(0..WORDS.len())];
        let d = defaults(rng);
        let atoms = |q: &str| -> Vec<String> {
            let p = qs::parse(q, d).unwrap_or_else(|x| panic!("case {i}: {q:?} {x:?}"));
            assert!(p.program.filters().is_empty(), "case {i}: {q:?}");
            assert_eq!(p.rev, None, "case {i}: {q:?}");
            for a in p.program.atoms() {
                assert_eq!(a.is_regex, d.regex, "case {i}: {q:?}");
            }
            p.program
                .atoms()
                .iter()
                .map(|a| a.pattern.clone())
                .collect()
        };
        let term = format!("{name}:{v}");
        let text = format!("{name}:{vtext}");
        let rewrite_of_in = |q: &str, d: Defaults| -> String {
            let e = qs::parse(q, d).expect_err(&format!("case {i}: {q:?} parsed"));
            assert_eq!(e.code, ErrorCode::UnsupportedQuery, "case {i}: {q:?}");
            let hint = e.hint.expect("a hint");
            hint.strip_prefix("to search for this text, write `")
                .and_then(|r| r.split_once("`; "))
                .map(|(r, _)| r.to_string())
                .unwrap_or_else(|| panic!("case {i}: {q:?}: {hint}"))
        };
        let rewrite_of = |q: &str| rewrite_of_in(q, d);
        // At a term's start: refused.
        let q = format!("{w} {term}");
        let e = qs::parse(&q, d).expect_err(&format!("case {i}: {q:?} parsed"));
        assert_eq!(e.code, ErrorCode::UnsupportedQuery, "case {i}: {q:?}");
        assert!(e.hint.is_some(), "case {i}: {q:?}");
        let commit_value = matches!(v, "diff" | "commit");
        if kind.needs_value() || (kind == qs::Reserved::Type && commit_value) {
            // The rewrite, as given, is the text search in this mode.
            let want = if d.regex {
                regex::escape(&text)
            } else {
                text.clone()
            };
            let rewrite = rewrite_of(&q);
            assert_eq!(
                atoms(&rewrite),
                std::slice::from_ref(&want),
                "case {i}: {q:?} {d:?}"
            );
            assert_eq!(
                atoms(&format!("{w} {rewrite}")),
                [w.to_string(), want.clone()],
                "case {i}: {q:?}"
            );
            if d.regex {
                // It matches the text, whole, and so nothing longer or
                // different: no metacharacter is left live.
                let r = regex::Regex::new(&format!("^(?:{want})$")).unwrap();
                assert!(r.is_match(&text), "case {i}: {q:?}");
            }
            // M1: in regex mode a term with a `\` gets a second reading,
            // the term quoted as it is (the literal mode's rewrite), for a
            // `\` that was a regex escape; and a hint without the lead
            // keeps nothing of either reading.
            let hint = qs::parse(&q, d).unwrap_err().hint.unwrap();
            let lit = rewrite_of_in(&q, Defaults { regex: false, ..d });
            let second = format!("; if a backslash in it was a regex escape, write `{lit}`; ");
            assert_eq!(
                hint.contains(&second),
                d.regex && text.contains('\\'),
                "case {i}: {q:?}: {hint}"
            );
            let rest = qs::hint_without_rewrite(&hint).unwrap();
            assert!(
                hint.ends_with(rest) && !rest.contains("regex escape") && !rest.contains(&lit),
                "case {i}: {q:?}: {rest}"
            );
            // Negated: the same rewrite with its `-`.
            let nq = format!("{w} -{term}");
            let neg = rewrite_of(&nq);
            assert_eq!(neg, format!("-{rewrite}"), "case {i}: {nq:?}");
            assert_eq!(
                atoms(&format!("{w} {neg}")),
                [w.to_string(), want.clone()],
                "case {i}: {nq:?}"
            );
        }
        if vi >= PLAIN_RVALUES {
            // A metacharacter behind a prefix is a regex of its own, and
            // may be an invalid one; the plain values model that part.
            return;
        }
        // Behind a prefix: one content atom, the text as written.
        let p = PREFIXES[rng.random_range(0..PREFIXES.len())];
        let t = format!("{p}{term}");
        assert_eq!(atoms(&format!("{w} {t}")), [w.to_string(), t.clone()]);
        // No value directly after one colon.
        let soft = match rng.random_range(0..3) {
            0 => (format!("{w} {name}::{v}"), format!("{name}::{v}")),
            1 => (format!("{name}: {w}"), format!("{name}:")),
            _ => (format!("({w} or {name}:)"), format!("{name}:")),
        };
        if kind.needs_value() {
            let got = atoms(&soft.0);
            assert_eq!(got.len(), 2, "case {i}: {:?}", soft.0);
            assert!(got.contains(&soft.1), "case {i}: {:?}", soft.0);
        } else {
            // Older than R31, unchanged: refused whatever follows.
            let e = qs::parse(&soft.0, d).expect_err(&format!("case {i}: {:?}", soft.0));
            assert_eq!(
                e.code,
                ErrorCode::UnsupportedQuery,
                "case {i}: {:?}",
                soft.0
            );
        }
    });
}

/// The model of backlog R40 (D74), over the parser's own table: a reserved
/// name of more than one letter in another case, one colon and a value, is
/// refused whatever its kind, with the lower-case spelling in the hint and
/// a rewrite that searches for exactly the term's text in the request's
/// mode (a negated term's keeps its `-`); with a second colon, with no
/// value, or behind a prefix it is content, for every kind. An upper-case
/// one-letter name of either table is refused with any value that does not
/// start with `/` or `\` (a drive path, text: the lane's narrowing).
#[test]
fn a_capitalised_reserved_name_is_refused_only_with_a_value() {
    const PREFIXES: &[&str] = &["x", "X", "my_", "a.", "sub", "0", "::", "li:", "/", "."];
    run_div("qs_capitalised_model", 2, |rng, i| {
        let (name, lower) = capitalised(rng);
        let vi = rng.random_range(0..RVALUES.len());
        let (v, vtext) = RVALUES[vi];
        let w = WORDS[rng.random_range(0..WORDS.len())];
        let d = defaults(rng);
        let atoms = |q: &str| -> Vec<String> {
            let p = qs::parse(q, d).unwrap_or_else(|x| panic!("case {i}: {q:?} {x:?}"));
            assert!(p.program.filters().is_empty(), "case {i}: {q:?}");
            assert_eq!(p.rev, None, "case {i}: {q:?}");
            p.program
                .atoms()
                .iter()
                .map(|a| a.pattern.clone())
                .collect()
        };
        let refusal = |q: &str, d: Defaults| -> (String, String) {
            let e = qs::parse(q, d).expect_err(&format!("case {i}: {q:?} parsed"));
            assert_eq!(e.code, ErrorCode::UnsupportedQuery, "case {i}: {q:?}");
            let hint = e.hint.expect("a hint");
            let rewrite = hint
                .strip_prefix("to search for this text, write `")
                .and_then(|r| r.split_once("`; "))
                .map(|(r, _)| r.to_string())
                .unwrap_or_else(|| panic!("case {i}: {q:?}: {hint}"));
            (e.detail.expect("a detail"), rewrite)
        };
        let term = format!("{name}:{v}");
        let text = format!("{name}:{vtext}");
        let want = if d.regex {
            regex::escape(&text)
        } else {
            text.clone()
        };
        let q = format!("{w} {term}");
        let (detail, rewrite) = refusal(&q, d);
        assert_eq!(
            detail,
            format!("`{name}:` is not in the query subset"),
            "case {i}"
        );
        let hint = qs::parse(&q, d).unwrap_err().hint.unwrap();
        assert!(
            hint.ends_with(&format!(
                "; field names are lower-case, and `{lower}:` is not in the query subset either"
            )),
            "case {i}: {q:?}: {hint}"
        );
        assert_eq!(
            atoms(&rewrite),
            std::slice::from_ref(&want),
            "case {i}: {q:?}"
        );
        let (_, neg) = refusal(&format!("{w} -{term}"), d);
        assert_eq!(neg, format!("-{rewrite}"), "case {i}");
        assert_eq!(
            atoms(&format!("{w} {neg}")),
            [w.to_string(), want.clone()],
            "case {i}: {q:?}"
        );
        // In a group and in an OR: refused (a value's own parentheses may
        // take the group's `)`, so the rewrite is compared for values
        // without any).
        for g in [format!("({w} {term})"), format!("{w} ({term} or {w})")] {
            let (_, r) = refusal(&g, d);
            if !v.contains(['(', ')']) {
                assert_eq!(r, rewrite, "case {i}: {g:?}");
            }
        }
        // An upper-case one-letter name of either table with the same
        // value: refused, a field alias as a miscased field and a reserved
        // alias as above, unless the value starts with `/`, or with `\` not
        // before regex punctuation (a drive path: text, the lane's
        // narrowing; `\.` is refused).
        let (lower, is_field) = one_letter(rng);
        let l = lower.to_uppercase();
        let lt = format!("{l}:{v}");
        let lq = format!("{w} {lt}");
        let drive = vtext.starts_with('/')
            || vtext.strip_prefix('\\').is_some_and(|r| {
                !r.starts_with(['.', '(', ')', '[', ']', '{', '}', '*', '+', '?', '|', '^'])
            });
        if drive {
            // The drive values of `RVALUES` are plain (`/x`): both modes.
            assert!(vi < PLAIN_RVALUES, "case {i}: {v:?}");
            assert_eq!(atoms(&lq), [w.to_string(), lt.clone()], "case {i}");
        } else {
            let (detail, lrw) = refusal(&lq, d);
            let (want_detail, tail) = if is_field {
                (
                    format!("`{l}:` is not a field"),
                    format!("; field names are lower-case, so for the field write `{lower}:`"),
                )
            } else {
                (
                    format!("`{l}:` is not in the query subset"),
                    format!(
                        "; field names are lower-case, and `{lower}:` is not in the query \
                         subset either"
                    ),
                )
            };
            assert_eq!(detail, want_detail, "case {i}: {lq:?}");
            let h = qs::parse(&lq, d).unwrap_err().hint.unwrap();
            assert!(h.ends_with(&tail), "case {i}: {lq:?}: {h}");
            let ltext = format!("{l}:{vtext}");
            let lwant = if d.regex {
                regex::escape(&ltext)
            } else {
                ltext
            };
            assert_eq!(atoms(&lrw), [lwant], "case {i}: {lq:?}");
        }
        if vi >= PLAIN_RVALUES {
            // A metacharacter unquoted is a regex of its own, and may be
            // an invalid one; the plain values model the rest.
            return;
        }
        // Behind a prefix: one content atom, the text as written.
        let p = PREFIXES[rng.random_range(0..PREFIXES.len())];
        let t = format!("{p}{term}");
        assert_eq!(atoms(&format!("{w} {t}")), [w.to_string(), t.clone()]);
        // No value directly after one colon: content, for every kind.
        let soft = match rng.random_range(0..4) {
            0 => (format!("{w} {name}::{v}"), format!("{name}::{v}")),
            1 => (format!("{name}: {w}"), format!("{name}:")),
            2 => (format!("{w} {name}:"), format!("{name}:")),
            _ => (format!("({w} or {name}:)"), format!("{name}:")),
        };
        let got = atoms(&soft.0);
        assert_eq!(got.len(), 2, "case {i}: {:?}", soft.0);
        assert!(got.contains(&soft.1), "case {i}: {:?}", soft.0);
        // In quotes: text.
        let quoted = format!("{w} \"{term}\"");
        assert_eq!(atoms(&quoted), [w.to_string(), text.clone()], "case {i}");
    });
}

/// The other side of the refusals: in quotes a reserved term, a field name
/// in another case and a `name@rev` are text, one atom each, as written,
/// and unquoted look-alikes (`File::open`, a longer word) stay content.
#[test]
fn quoted_reserved_terms_are_text() {
    const TEXT: &[&str] = &["type:diff", "type:commit", "repo:a@b", "meta.team:x"];
    const BARE: &[&str] = &[
        "File::open",
        "Repo::new",
        "subcontext:x",
        "coauthor:x",
        "x.message:y",
        "MyRepo:x",
        "Revisions:3",
        "C:/Windows",
        // A reserved name in another case without a value directly after
        // one colon, and an upper-case one-letter name before a drive path
        // or a second colon (backlog R40).
        "Author::new",
        "Type::Kind",
        "R:/x",
        "M:/y",
        "T::Clone",
    ];
    run_div("qs_quoted_reserved", 4, |rng, i| {
        let w = WORDS[rng.random_range(0..WORDS.len())];
        let d = defaults(rng);
        let (t, shown) = if rng.random_range(0..3) == 0 {
            let t = BARE[rng.random_range(0..BARE.len())].to_string();
            (t.clone(), t)
        } else {
            let t = match rng.random_range(0..5) {
                0 => TEXT[rng.random_range(0..TEXT.len())].to_string(),
                1 => format!("{}:x", miscased(rng)),
                2 => format!("{}:x", capitalised(rng).0),
                _ => {
                    let (name, _) = qs::RESERVED[rng.random_range(0..qs::RESERVED.len())];
                    format!("{name}:{}", RVALUES[rng.random_range(0..PLAIN_RVALUES)].0)
                }
            };
            let f = ["", "c:", "content:"][rng.random_range(0..3)];
            (t.clone(), format!("{f}\"{t}\""))
        };
        let q = match rng.random_range(0..5) {
            0 => format!("{w} {shown}"),
            1 => format!("{shown} {w}"),
            2 => format!("{w} -{shown}"),
            3 => format!("{w} or {shown}"),
            _ => format!("({w} {shown})"),
        };
        let p = qs::parse(&q, d).unwrap_or_else(|x| panic!("case {i}: {q:?} {x:?}"));
        let pats: Vec<&str> = p
            .program
            .atoms()
            .iter()
            .map(|a| a.pattern.as_str())
            .collect();
        assert_eq!(pats.len(), 2, "case {i}: {q:?}");
        assert!(
            pats.contains(&t.as_str()) && pats.contains(&w),
            "case {i}: {q:?}"
        );
        assert!(p.program.filters().is_empty(), "case {i}: {q:?}");
        assert_eq!(p.rev, None, "case {i}: {q:?}");
    });
}

// ------------------------------------------------------------------ rev:

const REV_POS: &[&str] = &[
    "main",
    "HEAD",
    "v1.0",
    "refs/heads/main",
    "tags/v1.0",
    "heads/release/*",
    "refs/tags/**",
    "refs/**",
];
const REV_NEG: &[&str] = &["!heads/wip/**", "!refs/tags/*-rc*", "!tags/*"];

fn rev_field(rng: &mut Rand) -> &'static str {
    ["rev", "revision"][rng.random_range(0..2)]
}

/// D63 items 1 to 3: `rev:` terms at the top level, in any position among
/// the other conjuncts, are exactly the `refs` list, and the program is the
/// one the query compiles to without them.
#[test]
fn rev_terms_become_the_refs_list_and_nothing_else() {
    run_div("qs_rev", 4, |rng, i| {
        let mut parts: Vec<String> = vec![WORDS[rng.random_range(0..WORDS.len())].to_string()];
        for _ in 0..rng.random_range(0..4) {
            if rng.random_range(0..3) == 0 {
                parts.push(FILTERS[rng.random_range(0..FILTERS.len())].to_string());
            } else {
                parts.push(conj_word(rng).0);
            }
        }
        let d = defaults(rng);
        let plain = parts.join(" ");
        let base = qs::parse(&plain, d).unwrap_or_else(|x| panic!("case {i}: {plain:?} {x:?}"));
        assert_eq!(base.rev, None, "case {i}: {plain:?}");
        // The positive entries: none, one term, or one OR group.
        let pos: Vec<&str> = (0..rng.random_range(0..4))
            .map(|_| REV_POS[rng.random_range(0..REV_POS.len())])
            .collect();
        let neg: Vec<&str> = (0..rng.random_range(0..3))
            .map(|_| REV_NEG[rng.random_range(0..REV_NEG.len())])
            .collect();
        let term = |rng: &mut Rand, v: &str| {
            if rng.random_range(0..4) == 0 {
                format!("{}:\"{v}\"", rev_field(rng))
            } else {
                format!("{}:{v}", rev_field(rng))
            }
        };
        // Insert each rev part at a random place; the negated ones keep
        // their relative order.
        let mut slots: Vec<(usize, String)> = Vec::new();
        match pos.len() {
            0 => {}
            1 if rng.random_range(0..2) == 0 => {
                slots.push((rng.random_range(0..=parts.len()), term(rng, pos[0])));
            }
            _ => {
                let g: Vec<String> = pos.iter().map(|v| term(rng, v)).collect();
                slots.push((
                    rng.random_range(0..=parts.len()),
                    format!("({})", g.join(" or ")),
                ));
            }
        }
        let mut at: Vec<usize> = neg
            .iter()
            .map(|_| rng.random_range(0..=parts.len()))
            .collect();
        at.sort();
        for (k, v) in at.into_iter().zip(&neg) {
            slots.push((k, term(rng, v)));
        }
        // Stable by slot, so equal slots keep the order pushed.
        slots.sort_by_key(|(k, _)| *k);
        let mut out: Vec<String> = Vec::new();
        let mut it = slots.into_iter().peekable();
        for (k, p) in parts.iter().enumerate() {
            while let Some((_, s)) = it.next_if(|(at, _)| *at == k) {
                out.push(s);
            }
            out.push(p.clone());
        }
        out.extend(it.map(|(_, s)| s));
        let q = out.join(" ");
        let p = qs::parse(&q, d).unwrap_or_else(|x| panic!("case {i}: {q:?} {x:?}"));
        let want: Vec<String> = pos.iter().chain(&neg).map(|v| v.to_string()).collect();
        assert_eq!(p.rev, (!want.is_empty()).then_some(want), "case {i}: {q:?}");
        // Nothing else changed: no atom, no filter, no formula.
        assert_eq!(
            format!("{:?} {:?}", p.program, p.select),
            format!("{:?} {:?}", base.program, base.select),
            "case {i}: {q:?}"
        );
    });
}

/// D63 items 2 and 3: outside a top-level AND position `rev:` is refused
/// with a rewrite. It is never dropped and never lifted out of a branch.
#[test]
fn misplaced_rev_never_parses() {
    run("qs_rev_misplaced", |rng, i| {
        let w = WORDS[rng.random_range(0..WORDS.len())];
        let v = WORDS[rng.random_range(0..WORDS.len())];
        let a = format!(
            "{}:{}",
            rev_field(rng),
            REV_POS[rng.random_range(0..REV_POS.len())]
        );
        let b = format!(
            "{}:{}",
            rev_field(rng),
            REV_POS[rng.random_range(0..REV_POS.len())]
        );
        let n = format!(
            "{}:{}",
            rev_field(rng),
            REV_NEG[rng.random_range(0..REV_NEG.len())]
        );
        let q = match rng.random_range(0..12) {
            0 => format!("{a} {b} {w}"),
            1 => format!("{a} {w} {b}"),
            2 => format!("{a} ({b} or {a}) {w}"),
            3 => format!("{a} or {w}"),
            4 => format!("{w} ({a} or {v})"),
            5 => format!("{w} ({v} or ({a} {v}))"),
            6 => format!("-{a} {w}"),
            7 => format!("-{n} {w}"),
            8 => format!("-({a} or {b}) {w}"),
            9 => format!("-({a} {v}) {w}"),
            10 => format!("({a} or {n}) {w}"),
            _ => format!("{w} ({a} or file:x)"),
        };
        let e = qs::parse(&q, defaults(rng)).expect_err(&format!("case {i}: {q:?} parsed"));
        assert_eq!(e.code, ErrorCode::UnsupportedQuery, "case {i}: {q:?}");
        assert!(e.hint.is_some(), "no rewrite for {q:?}");
    });
}

#[test]
fn nesting_and_size_limits_hold() {
    for extra in 0..4 {
        let n = MAX_DEPTH + extra;
        let q = format!("{}foo{}", "(".repeat(n), ")".repeat(n));
        let r = qs::parse(&q, Defaults::default());
        assert_eq!(r.is_ok(), n <= MAX_DEPTH, "depth {n}");
        if let Err(e) = r {
            assert_eq!(e.code, ErrorCode::InvalidQuery);
        }
    }
    let big = format!("foo {}", "x".repeat(MAX_QUERY_BYTES));
    assert_eq!(
        qs::parse(&big, Defaults::default()).unwrap_err().code,
        ErrorCode::InvalidQuery
    );
}
