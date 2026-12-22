//! The verifier's line-by-line scan against the per-line definition
//! (contracts §3), aimed at the buffer form that cannot cross a line
//! (`docs/status/regex-bound.md`, SF-1).
//!
//! 1. **Equality.** For generated content and generated regexes heavy in
//!    classes that hold `\n` (`\s`, `\S`, `\D`, `\W`, `[^x]`, `[\s\S]`,
//!    `[\x00-\xff]`), anchors at line edges (`^ $ \A \z \b \B`), case
//!    folding, and alternations where one branch could span lines,
//!    [`Verifier::scan_with`] returns exactly the lines of a naive
//!    `split_lines` + per-line `regex::bytes` scan, for windows of 1, 2, 3,
//!    7 and 64 bytes and the default. Content mixes CRLF, a lone `\r`,
//!    empty lines, NUL and high bytes, long lines and a last line with or
//!    without `\n`.
//! 2. **Linear work.** The work counters stay within a constant times the
//!    content length, on the generated cases and on the SF-1 shapes.
//! 3. **Stop.** A `stop` that fires returns `false` within one window.
//! 4. Patterns the query language refuses (`(?s)`, `(?m)`, inline flags,
//!    empty matches, a required `\n`) never reach the verifier.
//!
//! `LANTERNFISH_PROPTEST_CASES` scales the case count (default 3,000).

use std::cell::Cell;

use lanternfish_core::{Filters, Query, QueryClass, split_lines};
use lanternfish_index::search::{LineMatch, Verifier, WINDOW_BYTES};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use regex::bytes::Regex;

fn cases() -> usize {
    std::env::var("LANTERNFISH_PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3000)
}

fn query(pattern: &str, is_regex: bool, case_sensitive: bool) -> Query {
    Query {
        id: "v".into(),
        class: QueryClass::C7,
        pattern: pattern.into(),
        is_regex,
        case_sensitive,
        filters: Filters::default(),
        k: None,
    }
}

/// Content pieces: words, separators of every kind, CRLF and lone `\r`,
/// NUL and high bytes.
const PIECES: [&[u8]; 24] = [
    b"a",
    b"b",
    b"ab",
    b"q",
    b"x",
    b"X",
    b"foo",
    b"Foo_1",
    b" ",
    b"\t",
    b"  ",
    b"\n",
    b"\n",
    b"\n\n",
    b"\r\n",
    b"\r",
    b"\x0b\x0c",
    b"\0",
    b"\xff\xfe",
    b"\xc3\xa9",
    b".",
    b"-",
    b"9",
    b"_",
];

fn content(rng: &mut ChaCha8Rng) -> Vec<u8> {
    let mut d = Vec::new();
    let n = rng.random_range(0..40);
    for _ in 0..n {
        if rng.random_bool(0.03) {
            // A long line.
            let w = PIECES[rng.random_range(0..8)];
            for _ in 0..rng.random_range(20..200) {
                d.extend_from_slice(w);
            }
        } else {
            d.extend_from_slice(PIECES[rng.random_range(0..PIECES.len())]);
        }
    }
    match rng.random_range(0..4) {
        0 => d.push(b'\n'),
        1 => d.extend_from_slice(b"\r\n"),
        _ => {}
    }
    d
}

/// One atom; most can match `\n` in a multi-line buffer before the fix.
fn atom(rng: &mut ChaCha8Rng) -> String {
    const ATOMS: [&str; 30] = [
        r"\s",
        r"\S",
        r"\D",
        r"\W",
        r"\w",
        r"[^x]",
        r"[^a]",
        r"[\s\S]",
        r"[\x00-\xff]",
        r"[^\x00]",
        r"[[:space:]]",
        r"[^[:alpha:]]",
        r".",
        r"a",
        r"b",
        r"ab",
        r"q",
        r"x",
        r"foo",
        r"\r",
        r"\t",
        r" ",
        r"\x00",
        r"\xff",
        r"[0-9]",
        r"_",
        r"\.",
        r"[a-c]",
        r"\x0b",
        r"(?:a|\s)",
    ];
    ATOMS[rng.random_range(0..ATOMS.len())].to_string()
}

fn piece(rng: &mut ChaCha8Rng, depth: u32) -> String {
    let mut p = if depth < 2 && rng.random_bool(0.25) {
        let n = rng.random_range(2..=3);
        let alts: Vec<String> = (0..n).map(|_| seq(rng, depth + 1)).collect();
        format!("(?:{})", alts.join("|"))
    } else {
        atom(rng)
    };
    if rng.random_bool(0.35) {
        let rep =
            ["?", "*", "+", "{2}", "{1,3}", "{0,5}", "{3,}", "*?", "+?"][rng.random_range(0..9)];
        p = format!("(?:{p}){rep}");
    }
    p
}

fn seq(rng: &mut ChaCha8Rng, depth: u32) -> String {
    let mut out = String::new();
    if rng.random_bool(0.2) {
        out.push_str([r"^", r"\A", r"\b", r"\B"][rng.random_range(0..4)]);
    }
    for _ in 0..rng.random_range(1..=4) {
        out.push_str(&piece(rng, depth));
    }
    if rng.random_bool(0.2) {
        out.push_str([r"$", r"\z", r"\b", r"\B", r"\r$"][rng.random_range(0..5)]);
    }
    out
}

/// A generated regex, sometimes an alternation whose first branch can span
/// lines in a buffer form that keeps `\n` (the SF-1 shape).
fn pattern(rng: &mut ChaCha8Rng) -> String {
    let p = seq(rng, 0);
    match rng.random_range(0..6) {
        0 => format!(r"(?:\s|[^x]{{2,4}})*{p}|{}", atom(rng)),
        1 => format!("{p}|{}", seq(rng, 1)),
        _ => p,
    }
}

fn naive(re: &Regex, content: &[u8]) -> Vec<LineMatch> {
    split_lines(content)
        .filter(|(_, l)| re.is_match(l))
        .map(|(n, l)| {
            let start = l.as_ptr() as usize - content.as_ptr() as usize;
            (n, start..start + l.len())
        })
        .collect()
}

const WINDOWS: [usize; 6] = [1, 2, 3, 7, 64, WINDOW_BYTES];

/// The work bound asserted everywhere: searches touch each byte at most
/// twice (once in a search, once in a confirm) plus one byte per search.
fn assert_linear(what: &str, len: usize, searches: u64, bytes: u64) {
    let len = len as u64;
    assert!(
        bytes <= 2 * len + searches,
        "{what}: {bytes} work bytes for {len} content bytes ({searches} searches)"
    );
    assert!(
        searches <= len + 1,
        "{what}: {searches} searches for {len} bytes"
    );
}

#[test]
fn scan_equals_per_line_definition() {
    let mut rng = ChaCha8Rng::seed_from_u64(0x5F1_0001);
    let (mut checked, mut matched, mut refused, mut buffered) = (0usize, 0usize, 0usize, 0usize);
    for i in 0..cases() {
        let p = pattern(&mut rng);
        let q = query(&p, true, rng.random_bool(0.5));
        if q.validate().is_err() {
            refused += 1;
            continue;
        }
        let v = Verifier::new(&q).unwrap_or_else(|e| panic!("case {i} {p:?}: {e}"));
        let line = Regex::new(&q.effective_regex()).unwrap();
        if !p.contains(r"\A") && !p.contains(r"\z") {
            buffered += 1;
        }
        for _ in 0..4 {
            let c = content(&mut rng);
            let want = naive(&line, &c);
            matched += usize::from(!want.is_empty());
            for w in WINDOWS {
                let mut got = Vec::new();
                let (done, work) = v.scan_with(&c, &mut got, &|| false, w);
                assert!(done);
                assert_eq!(
                    got,
                    want,
                    "case {i}: pattern {p:?} case_sensitive {} window {w} content {:?}",
                    q.case_sensitive,
                    c.escape_ascii().to_string()
                );
                assert_linear(
                    &format!("case {i} {p:?} w {w}"),
                    c.len(),
                    work.searches,
                    work.bytes,
                );
            }
            let mut got = Vec::new();
            v.matching_lines(&c, &mut got);
            assert_eq!(got, want, "case {i}: {p:?} matching_lines");
            checked += 1;
        }
    }
    eprintln!("checked {checked}, matched {matched}, refused {refused}, buffered {buffered}");
    assert!(matched > checked / 4, "{matched} of {checked} matched");
    assert!(buffered > cases() / 2, "{buffered} buffered of {}", cases());
}

/// Literal queries go through the same scan (escaped bodies).
#[test]
fn literal_queries_equal_per_line_definition() {
    let mut rng = ChaCha8Rng::seed_from_u64(0x5F1_0002);
    for i in 0..cases() / 4 {
        let c = content(&mut rng);
        let start = rng.random_range(0..=c.len());
        let len = rng.random_range(1..=6usize).min(c.len() - start);
        let Ok(s) = std::str::from_utf8(&c[start..start + len]) else {
            continue;
        };
        let q = query(s, false, rng.random_bool(0.5));
        if q.validate().is_err() {
            continue;
        }
        let v = Verifier::new(&q).unwrap();
        let line = Regex::new(&q.effective_regex()).unwrap();
        let want = naive(&line, &c);
        for w in WINDOWS {
            let mut got = Vec::new();
            assert!(v.scan_with(&c, &mut got, &|| false, w).0);
            assert_eq!(got, want, "case {i}: literal {s:?} window {w}");
        }
    }
}

/// Hand-picked edges: CRLF and `$`, a last line without `\n`, empty lines,
/// `\b` at line edges, classes that are only `\n`.
#[test]
fn scan_edges() {
    let docs: [&[u8]; 8] = [
        b"",
        b"\n",
        b"\n\n\n",
        b"a",
        b"a\n",
        b"a\r\nb\r\n\r\nab\n x\nq",
        b"foo\nbar foo\r\n\nfoo",
        b"\xff\n\0a\n\tb \n",
    ];
    let pats = [
        r"a$",
        r"^a",
        r"\r$",
        r"^\s*$",
        r"^\s+$",
        r"[\s\S]+",
        r"[^x]+$",
        r"\bfoo\b",
        r"o\b",
        r"\Bo",
        r"\Afoo",
        r"foo\z",
        r"^[^\n]",
        r"[\n]|a",
        r"(\s|[^x]{3})*q|a",
        r"\W+b",
        r"\D\D",
        r"\xff",
        r"\x00a",
        r"[\x00-\xff]{3}",
    ];
    for p in pats {
        for cs in [true, false] {
            let q = query(p, true, cs);
            if q.validate().is_err() {
                continue;
            }
            let v = Verifier::new(&q).unwrap();
            let line = Regex::new(&q.effective_regex()).unwrap();
            for d in docs {
                let want = naive(&line, d);
                for w in WINDOWS {
                    let mut got = Vec::new();
                    assert!(v.scan_with(d, &mut got, &|| false, w).0);
                    assert_eq!(
                        got,
                        want,
                        "{p:?} cs={cs} w={w} {:?}",
                        d.escape_ascii().to_string()
                    );
                }
            }
        }
    }
}

/// Everything the query language refuses before a verifier exists. These
/// are the multi-line forms (`(?s)`, `(?m)`, a required `\n`) and empty
/// matches; the verifier never has to give them meaning.
#[test]
fn multi_line_forms_are_refused() {
    for p in [
        r"(?s)a.b",
        r"(?m)^a",
        r"(?s:.)",
        r"(?m:$)x",
        r"(?R)a$",
        r"(?u)\w",
        r"a\nb",
        r"(?:a\n)?b\n",
        r"[\n]",
        r"\n",
        r"a*",
        r"^",
        r"$",
        r"\b",
        r"(?:)",
    ] {
        assert!(
            query(p, true, true).validate().is_err(),
            "{p:?} was accepted"
        );
    }
}

fn mixed_lines(n: usize) -> Vec<u8> {
    let mut s = Vec::new();
    for i in 0..n {
        s.extend_from_slice(format!("let v{i} = a + b * {i};\n").as_bytes());
        if i % 7 == 0 {
            s.extend_from_slice(b"  \t\n\n");
        }
    }
    s
}

/// The SF-1 shapes: the work counters are linear in the line count, and
/// the answer equals the per-line definition.
#[test]
fn sf1_shapes_do_linear_work() {
    for p in [
        r"(\s|[^x]{1000})*q|a",
        r"\w((((([^x]){10,14}|\s|.|\w.\wab|xx\s[^x])*)+))*(x)+[a-z]..[^x]abb[^x].*.|\w(\s)+[a-z][a-c][^x](.){52}|[a-c]|\s",
        r"(?:[\s\S])*zzz|b",
        r"[^q]*q",
    ] {
        let q = query(p, true, true);
        q.validate().unwrap();
        let v = Verifier::new(&q).unwrap();
        let line = Regex::new(&q.effective_regex()).unwrap();
        let mut per_byte = Vec::new();
        for n in [100usize, 1000, 4000] {
            let c = mixed_lines(n);
            let mut got = Vec::new();
            let (done, work) = v.scan_with(&c, &mut got, &|| false, WINDOW_BYTES);
            assert!(done);
            assert_eq!(got, naive(&line, &c), "{p:?} n={n}");
            assert_linear(&format!("{p:?} n={n}"), c.len(), work.searches, work.bytes);
            per_byte.push(work.bytes as f64 / c.len() as f64);
        }
        eprintln!("{p:?}: work bytes per content byte {per_byte:?}");
    }
}

/// A stop that fires ends the scan before the next window (or the next
/// window's worth of lines on the per-line path), and reports it.
#[test]
fn stop_is_consulted_per_window() {
    let c = mixed_lines(20_000);
    for p in [r"(\s|[^x]{1000})*q|a", r"\Alet", r"zzz"] {
        let v = Verifier::new(&query(p, true, true)).unwrap();
        for w in [64usize, 4096, WINDOW_BYTES] {
            let calls = Cell::new(0usize);
            let mut got = Vec::new();
            let (done, work) = v.scan_with(
                &c,
                &mut got,
                &|| {
                    calls.set(calls.get() + 1);
                    calls.get() > 3
                },
                w,
            );
            assert!(!done, "{p:?} w={w}: not stopped");
            assert_eq!(calls.get(), 4, "{p:?} w={w}");
            // Three windows were searched: at most 3 windows plus a line
            // each of work, never the whole file.
            let line_max = 64u64;
            assert!(
                work.bytes <= 2 * 3 * (w as u64 + line_max) + work.searches,
                "{p:?} w={w}: {work:?}"
            );
            let mut all = Vec::new();
            assert!(v.scan_with(&c, &mut all, &|| false, w).0);
            assert!(got.len() < all.len() || all.is_empty(), "{p:?} w={w}");
            assert_eq!(got[..], all[..got.len()], "{p:?} w={w}: not a prefix");
        }
    }
}

/// Review M1: many short matching lines in one window, with patterns over
/// random `a`/`b` lines chosen to make the lazy DFA grow
/// (`[ab]*a[ab]{n}c`). The test guards against extra work per search that
/// grows with the rest of the window, which makes one window's cost grow
/// with the square of its line count. It does not catch the bounded
/// backtracker, which once did that (64 KB took 42 times the 16 KB time
/// instead of 4): 64 KB of this content does not fill the lazy DFA's cache
/// once, so the DFA never gives up and no fallback runs. The unit test
/// `the_fallback_does_not_depend_on_the_rest_of_the_window` in `search.rs`
/// guards that. `ScanWork` cannot see engine internals, so this compares
/// times within one run: the best warm scan at 16 KB and at 64 KB, one
/// window each, taken in turns so that a slow spell on a loaded machine
/// falls on both sizes. It takes 50 rounds, and up to 500 while the ratio
/// is still over the bound. Noise only adds time, so more rounds bring
/// each best closer to the real cost; a quadratic cost that dominates the
/// time stays over the bound. Linear is 4.
#[test]
fn one_window_of_matching_lines_scales_linearly() {
    let mut seed = 0x1234_5678u64;
    let mut c = Vec::new();
    while c.len() < 64_000 {
        for _ in 0..30 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            c.push(if seed % 2 == 0 { b'a' } else { b'b' });
        }
        c.push(b'\n');
    }
    let time = |v: &Verifier, d: &[u8], out: &mut Vec<LineMatch>| {
        out.clear();
        let t = std::time::Instant::now();
        v.scan_with(d, out, &|| false, WINDOW_BYTES);
        t.elapsed()
    };
    for p in [r"[ab]*a[ab]{20}c|b", r"[^x]*a[^x]{40}c|b"] {
        let v = Verifier::new(&query(p, true, true)).unwrap();
        let small = &c[..=c[..16_000].iter().rposition(|&b| b == b'\n').unwrap()];
        let mut out = Vec::new();
        time(&v, small, &mut out);
        time(&v, &c, &mut out);
        let (mut ts, mut tl) = (std::time::Duration::MAX, std::time::Duration::MAX);
        let mut ratio = f64::INFINITY;
        for round in 1..=500 {
            ts = ts.min(time(&v, small, &mut out));
            tl = tl.min(time(&v, &c, &mut out));
            ratio = tl.as_secs_f64() / ts.as_secs_f64();
            if round >= 50 && ratio < 6.5 {
                break;
            }
        }
        eprintln!("{p}: 16 KB {ts:?}, 64 KB {tl:?}, ratio {ratio:.1}");
        assert!(
            ratio < 6.5,
            "{p}: 64 KB took {ratio:.1} times 16 KB ({ts:?}, {tl:?})"
        );
    }
}
