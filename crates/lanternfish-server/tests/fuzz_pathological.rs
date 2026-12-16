//! Bounded time and memory for pathological patterns, through the whole
//! request path (`search_code`: parser, admission pre-check, planner,
//! index, verification) over a small real index.
//!
//! Inputs: seeded random regexes from a grammar that favours the shapes
//! that blow up literal extraction, gram planning or automaton size
//! (concatenated alternations, nested and large counted repetitions,
//! class products, deep nesting, huge alternations, `.*` chains), as
//! content atoms (structured and D8), as `file:`/`repo:` filter values
//! (which skip the content pre-check and rely on the regex size limit), and
//! up to the query size limit.
//!
//! Property: every call returns (an answer or a documented error) within
//! [`BOUND`] in a debug build, and the answer, when there is one, is
//! complete or discloses why not. The slowest case is printed;
//! `LANTERNFISH_FUZZ_TRACE=1` prints every case before it runs.
//!
//! **SF-1** (`docs/status/soak-fuzz.md`, fixed in
//! `docs/status/regex-bound.md`): verification time was superlinear in a
//! file's line count for a regex whose buffer form could span lines
//! (`(\s|[^x]{1000})*q|a`: 4,000 lines 41 s, release build). The buffer
//! form can no longer cross a line, and every search is bounded to a
//! window that ends at a line end. `sf1_*` are the two repros, now gating;
//! `generated_regexes_do_linear_verifier_work` checks the verifier's work
//! counters against the content size for generated regexes with large
//! counts; `time_budget_*` check the honest stop.

#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/fuzz.rs"]
mod fuzz;

use std::sync::Arc;
use std::time::{Duration, Instant};

use corpus::{build_index, make_corpus};
use fuzz::{Rand, run_div};
use lanternfish_server::admission::CancelToken;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::principal::Principal;
use lanternfish_server::search_code::{SearchCodeArgs, search_code};
use lanternfish_server::snapshot::StaticSource;
use lanternfish_server::visibility::AllVisible;
use rand::Rng;
use serde_json::{Value, json};

/// Per call, debug build, on a loaded machine.
const BOUND: Duration = Duration::from_secs(10);

const CODES: &[&str] = &[
    "invalid_query",
    "unsupported_query",
    "unsupported_regex",
    "regex_too_complex",
    "invalid_argument",
];

fn atom(rng: &mut Rand) -> String {
    [
        "a",
        "b",
        "ab",
        ".",
        "[a-z]",
        "\\w",
        "\\d",
        "[^x]",
        "\\s",
        "\u{e9}",
        "x",
        "\\.",
        "[[:alpha:]]",
    ][rng.random_range(0..13)]
    .to_string()
}

fn rx(rng: &mut Rand, depth: usize) -> String {
    if depth > 6 || rng.random_range(0..4) == 0 {
        return atom(rng);
    }
    match rng.random_range(0..9) {
        0 => format!("({})", rx(rng, depth + 1)),
        1 => (0..rng.random_range(2..6))
            .map(|_| rx(rng, depth + 1))
            .collect::<Vec<_>>()
            .join("|"),
        2 | 3 => (0..rng.random_range(2..5))
            .map(|_| rx(rng, depth + 1))
            .collect(),
        4 => format!(
            "({}){}",
            rx(rng, depth + 1),
            ["*", "+", "?"][rng.random_range(0..3)]
        ),
        5 => {
            // Counts up to ~1,100, the size of the SF-1 seed's.
            let top = [100, 1000][rng.random_range(0..2)];
            let m = rng.random_range(0..top);
            let n = m + rng.random_range(0..140);
            format!("({}){{{m},{n}}}", rx(rng, depth + 1))
        }
        6 => format!("({}){{{}}}", rx(rng, depth + 1), rng.random_range(1..60)),
        7 => format!("{}.*{}", rx(rng, depth + 1), rx(rng, depth + 1)),
        _ => format!("[{}-{}]", 'a', ['c', 'z'][rng.random_range(0..2)]),
    }
}

fn family(rng: &mut Rand) -> String {
    match rng.random_range(0..12) {
        0 => "(a|b)".repeat(rng.random_range(10..60)),
        1 => format!("[a-z]{{{}}}", rng.random_range(10..1000)),
        2 => format!(
            "(a{{0,{}}}){{0,{}}}",
            rng.random_range(10..200),
            rng.random_range(10..200)
        ),
        3 => (0..rng.random_range(500..3000))
            .map(|k| format!("w{k}x"))
            .collect::<Vec<_>>()
            .join("|"),
        4 => format!("\\w{{{}}}x", rng.random_range(100..1000)),
        5 => "(.*a)".repeat(rng.random_range(5..40)),
        6 => {
            let d = rng.random_range(10..80);
            format!("{}a{}", "((a|b)+".repeat(d), ")".repeat(d))
        }
        7 => "(ab|cd|ef)(gh|ij|kl)".repeat(rng.random_range(5..30)),
        8 => format!("[ab][cd][ef]{}", "[a-z0-9]".repeat(rng.random_range(5..50))),
        9 => format!("(\\w+\\s*){{{}}}", rng.random_range(10..300)),
        10 => "a".repeat(rng.random_range(3000..17000)),
        _ => rx(rng, 0),
    }
}

fn quote(v: &str) -> String {
    let mut s = String::from("\"");
    for c in v.chars() {
        if c == '\\' || c == '"' {
            s.push('\\');
        }
        s.push(c);
    }
    s.push('"');
    s
}

fn args(rng: &mut Rand) -> Value {
    let p = family(rng);
    let mut a = match rng.random_range(0..5) {
        0 => json!({"query": p, "regex": true}),
        1 => json!({"query": p, "regex": false, "case_sensitive": false}),
        2 => json!({"query": format!("{} alpha", quote(&p)), "syntax": "zoekt"}),
        3 => json!({"query": format!("file:{} alpha", quote(&p)), "syntax": "zoekt"}),
        _ => {
            json!({"query": format!("repo:{} -{} alpha", quote(&p), quote(&p)), "syntax": "zoekt"})
        }
    };
    if rng.random_range(0..2) == 0 {
        a["k"] = Value::Null;
    }
    a["refs"] = json!(["refs/**"]);
    a
}

/// The corpus: a 60 KB line of `a`, a 40 KB line of short words, 2,000
/// short mixed lines in 20 files (see SF-1), and a file whose long line
/// ends in `b`.
fn corpus_core(dir: &std::path::Path) -> Core {
    let long_a = "a".repeat(60_000);
    let words: String = (0..3000).map(|k| format!("w{k}x ab cd ")).collect();
    let mut files: Vec<(&'static str, String)> =
        vec![("long.txt", long_a.clone()), ("words.txt", words)];
    const NAMES: [&str; 20] = [
        "m/0.rs", "m/1.rs", "m/2.rs", "m/3.rs", "m/4.rs", "m/5.rs", "m/6.rs", "m/7.rs", "m/8.rs",
        "m/9.rs", "m/10.rs", "m/11.rs", "m/12.rs", "m/13.rs", "m/14.rs", "m/15.rs", "m/16.rs",
        "m/17.rs", "m/18.rs", "m/19.rs",
    ];
    for (j, name) in NAMES.iter().enumerate() {
        files.push((name, mixed_lines(j * 100, 100)));
    }
    core_of(
        dir,
        vec![
            ("h/a", "main", vec![("main", files)]),
            (
                "h/b",
                "main",
                vec![("main", vec![("x/alpha.go", format!("alpha\n{long_a}b\n"))])],
            ),
        ],
    )
}

fn mixed_lines(from: usize, n: usize) -> String {
    (from..from + n)
        .map(|k| format!("alpha{k} [a-z] ({k}) \u{e9}\n"))
        .collect()
}

fn core_of(dir: &std::path::Path, specs: Vec<corpus::RepoSpec>) -> Core {
    let m = make_corpus(&dir.join("git"), "patho", specs);
    let snap = build_index(&m, &dir.join("idx"));
    let clock = Arc::new(ManualClock::fixed());
    Core::with_config(
        Arc::new(StaticSource::new(snap)),
        Arc::new(AllVisible::new(clock.now())),
        clock,
        CoreConfig::default(),
    )
}

#[test]
fn pathological_patterns_finish_in_bounded_time() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let core = corpus_core(dir.path());
    let mut slowest = (Duration::ZERO, String::new());
    let (mut ok, mut err) = (0usize, 0usize);
    run_div("pathological", 500, |rng, i| {
        let a = args(rng);
        let sa: SearchCodeArgs = serde_json::from_value(a.clone()).unwrap();
        if std::env::var_os("LANTERNFISH_FUZZ_TRACE").is_some() {
            eprintln!("case {i}: {a}");
        }
        let t = Instant::now();
        let r = search_code(&core, &Principal::user("alice"), &sa, CancelToken::new());
        let el = t.elapsed();
        let short: String = a.to_string().chars().take(300).collect();
        assert!(el < BOUND, "case {i}: {el:?} for {short}");
        if el > slowest.0 {
            slowest = (el, short.clone());
        }
        match r {
            Ok(v) => {
                ok += 1;
                let v = serde_json::to_value(v).unwrap();
                // A budget stop is allowed only if it is disclosed.
                if v["complete"] != true {
                    assert!(
                        !v["skipped"].as_array().is_none_or(Vec::is_empty),
                        "case {i}: incomplete without a reason: {short}"
                    );
                }
            }
            Err(e) => {
                err += 1;
                let code = e.to_json()["error"]["code"].as_str().unwrap().to_string();
                assert!(
                    CODES.contains(&code.as_str()),
                    "case {i}: {code} for {short}"
                );
            }
        }
    });
    eprintln!(
        "pathological: {ok} answered, {err} refused; slowest {:?}: {}",
        slowest.0, slowest.1
    );
    assert!(ok > 0 && err > 0, "{ok} answered, {err} refused");
}

/// The matched-line count of a `mode: files` answer, asserting it is
/// complete.
fn complete_match_count(v: &Value, what: &str) -> u64 {
    assert_eq!(v["complete"], true, "{what}: {}", v["skipped"]);
    v["results"]
        .as_array()
        .unwrap_or_else(|| panic!("{what}: {v}"))
        .iter()
        .map(|r| r["match_count"].as_u64().unwrap())
        .sum()
}

/// Run `query` over one file of `n` mixed lines, under a token with a
/// time budget of [`BOUND`]: a complete answer is the proof the work
/// fitted in it (the stopwatch only catches a hang).
fn one_file_answer(n: usize, query: &str, token: CancelToken) -> (Value, Duration) {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let core = core_of(
        dir.path(),
        vec![(
            "h/a",
            "main",
            vec![("main", vec![("m.rs", mixed_lines(0, n))])],
        )],
    );
    let a: SearchCodeArgs =
        serde_json::from_value(json!({"query": query, "regex": true, "k": null, "mode": "files"}))
            .unwrap();
    let t = Instant::now();
    let r = search_code(&core, &Principal::user("alice"), &a, token).expect("an answer");
    (serde_json::to_value(r).unwrap(), t.elapsed())
}

/// SF-1: one file of 4,000 short lines and a regex whose old buffer form
/// spanned lines. Took 41 s in a release build when found (79 s under
/// load); every line holds an `a`.
#[test]
fn sf1_buffer_scan_is_linear_in_lines() {
    let (v, el) = one_file_answer(
        4000,
        r"(\s|[^x]{1000})*q|a",
        CancelToken::with_budget(BOUND),
    );
    assert_eq!(complete_match_count(&v, "SF-1"), 4000);
    eprintln!("SF-1: 4,000 lines in {el:?}");
    assert!(el < 3 * BOUND, "SF-1: {el:?} for 4,000 lines");
}

/// SF-1, second shape: a larger NFA (seed 1 case 379: several large
/// counted repetitions under `*` and `+`, with `\s` and `.` inside). One
/// file of 400 short lines took 38 s in a release build; here 4,000.
#[test]
fn sf1_large_nfa_over_a_few_hundred_lines() {
    let p = r"\w((((([^x]){1003,1140}|\s|.|\w.\wab|xx\s[^x])*)+))*(x)+[a-z]..[^x]abb[^x].*.|\w(\s)+[a-z][a-c][^x](.){52}|[a-c]|\s|\.\s[a-c](\..*\d)+|.(a)*(a){699,731}.*bx.*((([a-z])*){4}){39}((b)){581,657}.*(\d)?(\.){665,769}\d";
    for n in [400, 4000] {
        let (v, el) = one_file_answer(n, p, CancelToken::with_budget(BOUND));
        assert_eq!(complete_match_count(&v, "SF-1 large NFA"), n as u64);
        eprintln!("SF-1 large NFA: {n} lines in {el:?}");
        assert!(el < 3 * BOUND, "SF-1: {el:?} for {n} lines");
    }
}

/// The honest stop: a time budget that has run out gives `complete:false`
/// with `budget` skips that name the time budget, never an error, a hang
/// or a short answer passed off as complete. A zero budget stops before
/// the first file; a small one can stop inside a file (each verifier
/// window consults it), and the file is then counted as unverified.
#[test]
fn time_budget_stops_honestly() {
    let p = r"\w((((([^x]){1003,1140}|\s|.|\w.\wab|xx\s[^x])*)+))*(x)+[a-z]..[^x]abb[^x].*.|\w(\s)+[a-z][a-c][^x](.){52}|[a-c]|\s";
    for budget in [Duration::ZERO, Duration::from_millis(1)] {
        let (v, el) = one_file_answer(30_000, p, CancelToken::with_budget(budget));
        let what = format!("budget {budget:?}");
        if v["complete"] == true {
            // A machine fast enough to verify 0.8 MB in 1 ms: nothing to
            // check but the answer.
            assert!(!budget.is_zero(), "{what}: a zero budget completed");
            assert_eq!(complete_match_count(&v, &what), 30_000);
            continue;
        }
        assert_eq!(v["truncation_reason"]["kind"], "budget", "{what}: {v}");
        assert!(v["results"].as_array().unwrap().is_empty(), "{what}: {v}");
        let sk = v["skipped"].as_array().unwrap();
        assert_eq!(sk.len(), 1, "{what}: {v}");
        assert_eq!(sk[0]["reason"], "budget", "{what}");
        assert_eq!(sk[0]["count"], 1, "{what}");
        let hint = sk[0]["suggested"]["hint"].as_str().unwrap();
        assert!(hint.contains("time budget"), "{what}: {hint}");
        // The stop itself is asserted above; the clock only catches a hang
        // (the window-level stop is asserted by work counters in
        // `lanternfish-index/tests/verifier_lines.rs`).
        assert!(el < 6 * BOUND, "{what}: {el:?}");
    }
}

/// The server's class default applies to a token without a budget of its
/// own (every transport's token), and the leak profile turns it off.
#[test]
fn time_budget_class_default_applies() {
    use lanternfish_server::admission::Budgets;
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let m = make_corpus(
        &dir.path().join("git"),
        "patho",
        vec![(
            "h/a",
            "main",
            vec![("main", vec![("m.rs", mixed_lines(0, 200))])],
        )],
    );
    let snap = build_index(&m, &dir.path().join("idx"));
    let clock = Arc::new(ManualClock::fixed());
    // (k, which class default is set, expected complete). The interactive
    // stop's hint points to the batch class; neither suggests a plain retry.
    for (k, interactive, wall, complete) in [
        (json!(null), false, Some(Duration::ZERO), false),
        (json!(null), false, None, true),
        (json!(5), true, Some(Duration::ZERO), false),
        (json!(5), true, None, true),
    ] {
        let mut budgets = Budgets::default();
        if interactive {
            budgets.wall_interactive = wall;
        } else {
            budgets.wall_batch = wall;
        }
        let core = Core::with_config(
            Arc::new(StaticSource::new(snap.clone())),
            Arc::new(AllVisible::new(clock.now())),
            clock.clone(),
            CoreConfig {
                budgets,
                ..CoreConfig::default()
            },
        );
        let a: SearchCodeArgs =
            serde_json::from_value(json!({"query": "alpha", "k": k, "mode": "files"})).unwrap();
        let r = search_code(&core, &Principal::user("alice"), &a, CancelToken::new()).unwrap();
        let v = serde_json::to_value(r).unwrap();
        assert_eq!(v["complete"], complete, "k {k} {wall:?}: {v}");
        if !complete {
            let hint = v["skipped"][0]["suggested"]["hint"].as_str().unwrap();
            assert!(hint.contains("time budget (0.000 s)"), "{hint}");
            assert!(hint.contains("narrow"), "{hint}");
            assert_eq!(hint.contains("without k"), interactive, "{hint}");
        }
    }
}

/// Verification never touches a repository the caller cannot read: the
/// pathological file sits in a hidden repo. For a caller who cannot see
/// it, the post-ACL counters (candidates, verified documents and bytes)
/// and the answer are those of an index built without that repo, and a
/// tight time budget gives the same complete answer on both.
#[test]
fn hidden_pathological_content_costs_nothing() {
    use lanternfish_core::{Filters, Query, QueryClass};
    use lanternfish_server::visibility::{RefSetVisibility, Visibility};
    let p = r"\w((((([^x]){1003,1140}|\s|.|\w.\wab|xx\s[^x])*)+))*(x)+[a-z]..[^x]abb[^x].*.|\w(\s)+[a-z][a-c][^x](.){52}|[a-c]|\s";
    let open = || {
        (
            "h/open",
            "main",
            vec![("main", vec![("o.rs", mixed_lines(0, 20))])],
        )
    };
    let mut seen = Vec::new();
    for with_hidden in [true, false] {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let mut specs = vec![open()];
        if with_hidden {
            specs.push((
                "h/hidden",
                "main",
                vec![("main", vec![("m.rs", mixed_lines(100, 30_000))])],
            ));
        }
        let m = make_corpus(&dir.path().join("git"), "patho", specs);
        let snap = build_index(&m, &dir.path().join("idx"));
        let clock = Arc::new(ManualClock::fixed());
        let vis: Arc<dyn Visibility> = Arc::new(
            RefSetVisibility::from_rules([("bob", &["h/open"][..])], clock.now()).unwrap(),
        );
        let core = Core::with_config(
            Arc::new(StaticSource::new(snap)),
            vis,
            clock,
            CoreConfig::default(),
        );
        // Core level: the post-ACL work counters.
        let ctx = core.begin(&Principal::user("bob"), None).unwrap();
        let q = Query {
            id: "h".into(),
            class: QueryClass::C7,
            pattern: p.into(),
            is_regex: true,
            case_sensitive: true,
            filters: Filters::default(),
            k: None,
        };
        let o = ctx.search(&q, &ctx.all_refs_scope(None), None).unwrap();
        assert!(o.complete);
        assert_eq!(o.stats.candidate_docs, 1, "{with_hidden}: {:?}", o.stats);
        assert_eq!(o.stats.verified_docs, 1, "{with_hidden}: {:?}", o.stats);
        let groups: Vec<_> = o
            .groups
            .iter()
            .map(|g| (g.path.clone(), g.lines.clone()))
            .collect();
        // Tool level, under a tight time budget.
        let a: SearchCodeArgs = serde_json::from_value(
            json!({"query": p, "regex": true, "k": null, "mode": "files", "refs": ["refs/**"]}),
        )
        .unwrap();
        let r = search_code(
            &core,
            &Principal::user("bob"),
            &a,
            CancelToken::with_budget(Duration::from_secs(2)),
        )
        .unwrap();
        let v = serde_json::to_value(r).unwrap();
        assert_eq!(complete_match_count(&v, "bob"), 20);
        assert!(!v.to_string().contains("hidden"), "{v}");
        let rows: Vec<String> = v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                format!(
                    "{} {} {} {}",
                    r["repo"], r["ref"], r["path"], r["match_count"]
                )
            })
            .collect();
        seen.push((o.stats, groups, rows, v["skipped"].clone()));
    }
    assert_eq!(
        seen[0], seen[1],
        "the hidden repo changed bob's work or answer"
    );
}

/// Generated regexes (the grammar above, with counts up to ~1,100) that
/// admission accepts: the index verifier's work counters stay linear in
/// the content, on files of short lines up to 8,000 lines, and the answer
/// equals the per-line definition.
#[test]
fn generated_regexes_do_linear_verifier_work() {
    use lanternfish_core::{Filters, Query, QueryClass, split_lines};
    use lanternfish_index::search::{Verifier, WINDOW_BYTES};
    use lanternfish_server::admission::check_query;
    let big = mixed_lines(0, 8000);
    let small = mixed_lines(0, 300);
    let (mut admitted, mut matched) = (0usize, 0usize);
    run_div("linear work", 1000, |rng, i| {
        // Half the cases put a simple branch after the generated one, the
        // SF-1 shape (`(\s|[^x]{1000})*q|a`), so answers are often non-empty
        // while the first branch keeps its threads alive.
        let p = match rng.random_range(0..2) {
            0 => format!("{}|{}", family(rng), atom(rng)),
            _ => family(rng),
        };
        let q = Query {
            id: "w".into(),
            class: QueryClass::C7,
            pattern: p.clone(),
            is_regex: true,
            case_sensitive: rng.random_range(0..2) == 0,
            filters: Filters::default(),
            k: None,
        };
        if check_query(&q).is_err() {
            return;
        }
        admitted += 1;
        let v = Verifier::new(&q).unwrap();
        let line = regex::bytes::Regex::new(&q.effective_regex()).unwrap();
        let short: String = p.chars().take(200).collect();
        for (name, c) in [("small", small.as_bytes()), ("big", big.as_bytes())] {
            let mut got = Vec::new();
            let t = Instant::now();
            let (done, work) = v.scan_with(c, &mut got, &|| false, WINDOW_BYTES);
            let el = t.elapsed();
            assert!(done);
            let len = c.len() as u64;
            assert!(
                work.bytes <= 2 * len + work.searches && work.searches <= len + 1,
                "case {i} {name}: {work:?} for {len} bytes: {short}"
            );
            assert!(el < BOUND, "case {i} {name}: {el:?}: {short}");
            let want: Vec<u64> = split_lines(c)
                .filter(|(_, l)| line.is_match(l))
                .map(|(n, _)| n)
                .collect();
            let got: Vec<u64> = got.into_iter().map(|(n, _)| n).collect();
            assert_eq!(got, want, "case {i} {name}: {short}");
            matched += usize::from(!want.is_empty());
        }
    });
    eprintln!("linear work: {admitted} admitted, {matched} non-empty");
    assert!(
        admitted > 10 && matched > 5,
        "{admitted} admitted, {matched} non-empty"
    );
}
