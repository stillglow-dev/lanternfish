//! Oracle-breaker cases the fixtures cannot exercise, on a synthetic repo:
//! non-ASCII literals under quantifiers, raw high bytes, `\v` vs `\s`,
//! case folding of negated classes, BOMs, bare `\r`, CR-only lines.
//! rg, grep and the brute-force reference must agree exactly on each.

mod common;

use common::{Reference, query, run, synthetic_repo};
use lanternfish_core::{Engine, QueryClass};
use lanternfish_oracle::tool::{self, Prepared, Tool};
use lanternfish_oracle::{GrepOracle, RgOracle, Status, compare};

const FILES: &[(&str, &[u8])] = &[
    ("multibyte.txt", b"\xc3\xa9\xa9 x\n\xc3\xa9\xc3\xa9 y\n"),
    ("vt.txt", b"ab\x0bcd\nab cd\nab\x0ccd\n"),
    ("latin1.txt", b"caf\xe9 \xc9t\xe9\nCAF\xc9\n"),
    ("bom.txt", b"\xef\xbb\xbfBOM_MARKER line\nBOM_MARKER two\n"),
    ("cr.txt", b"a\rb\n\r\n\r\nlone\r"),
    ("case.txt", b"Atop\natop\n_top\n9top\n"),
    ("words.txt", b"foo-bar foo_bar\n\xe9foo\xe9\n"),
];

/// (pattern, is_regex, case_sensitive, expected hit count)
const CASES: &[(&str, bool, bool, usize)] = &[
    // Rust repeats the whole character; naive PCRE2 would repeat one byte.
    (r"é+ x", true, true, 0),
    (r"é+ y", true, true, 1),
    (r"(?:é)+ x", true, true, 0),
    (r"\xC3\xA9\xA9", true, true, 1),
    (r"\x{E9}", true, true, 2),
    (r"\xE9", true, true, 2),
    (r"\xC9", true, false, 2),
    (r"caf\xE9", true, false, 1),
    ("café", false, true, 0),
    // \s includes \v (and \f) under (?-u); \v is only \x0B.
    (r"b\scd", true, true, 3),
    (r"b\vcd", true, true, 1),
    (r"b[[:space:]]cd", true, true, 3),
    (r"b[[:blank:]]cd", true, true, 1),
    // The BOM is content; it is never stripped.
    (r"^BOM_MARKER", true, true, 1),
    ("BOM_MARKER", false, true, 2),
    (r"^\xEF\xBB\xBF", true, true, 1),
    // A bare \r is an ordinary byte; `.` matches it; only \n ends lines.
    (r"a.b", true, true, 1),
    (r"^\r$", true, true, 2),
    (r"lone\r$", true, true, 1),
    (r"lone$", true, true, 0),
    // Case folding happens before negation.
    (r"[^a]top", true, false, 2),
    (r"[^a]top", true, true, 3),
    (r"[[:^lower:]]top", true, false, 2),
    (r"\Wtop", true, false, 0),
    // ASCII word boundaries: é bytes are not word characters.
    (r"\bfoo\b", true, true, 2),
    (r"\Bfoo", true, true, 0),
    (r"foo\B", true, true, 1),
];

#[test]
fn synthetic_breakers_agree() {
    let dir = tempfile::tempdir().unwrap();
    let m = synthetic_repo(dir.path(), FILES);
    let index_dir = dir.path().join("index");
    std::fs::create_dir_all(&index_dir).unwrap();
    let mut rg = RgOracle::legacy_d2();
    let stats = rg.index(&m, &index_dir).unwrap();
    assert_eq!(stats.unique_blobs, FILES.len() as u64);
    let mut grep = GrepOracle::legacy_d2();
    grep.open(&m, &index_dir).unwrap();
    let reference = Reference::new(&m);

    let mut failures = Vec::new();
    for (i, &(pattern, is_regex, cs, expected)) in CASES.iter().enumerate() {
        let q = query(
            &format!("S{i:02}"),
            QueryClass::C7,
            pattern,
            is_regex,
            cs,
            None,
        );
        let (a, b, truth) = (run(&rg, &q), run(&grep, &q), reference.search(&q));
        let r = compare(&q.id, &a, &b, Some(&truth), None);
        if r.status != Status::Agree || a.len() != expected {
            failures.push(format!(
                "{} {pattern:?} cs={cs}: rg={} grep={} ref={} expected={expected} {:?}",
                q.id,
                a.len(),
                b.len(),
                truth.len(),
                r.status
            ));
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

/// The translation matters: raw `é+ x` handed to PCRE2 in non-UTF mode
/// matches `é\xA9 x`, which Rust's `(?-u)é+ x` does not.
#[test]
fn naive_pcre_would_disagree() {
    let dir = tempfile::tempdir().unwrap();
    let m = synthetic_repo(dir.path(), FILES);
    let index_dir = dir.path().join("index");
    std::fs::create_dir_all(&index_dir).unwrap();
    let mut grep = GrepOracle::legacy_d2();
    grep.index(&m, &index_dir).unwrap();
    let loaded = grep.inner().loaded().unwrap();
    let files: Vec<String> = loaded.index.blobs.keys().map(tool::rel_path).collect();
    let naive = Prepared {
        flags: ["--text", "--line-number", "--with-filename", "--null", "-P"]
            .map(String::from)
            .to_vec(),
        pattern: "é+ x".into(),
    };
    let far = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let tool::BatchOutcome::Done(hits) =
        tool::run_batch(Tool::Grep, &naive, loaded.store.root(), &files, far).unwrap()
    else {
        panic!("naive grep timed out");
    };
    assert_eq!(hits.len(), 1, "naive PCRE2 matches the byte-repeat line");
    let q = query("naive", QueryClass::C7, "é+ x", true, true, None);
    assert!(run(&grep, &q).is_empty());
}

/// A literal with a NUL byte is a valid query (the NUL may sit past the
/// 8 KiB binary probe), but a NUL cannot be passed in a process argument.
/// rg must get it as `\x00` and grep through `-P`, never fail at spawn.
#[test]
fn nul_in_a_literal_reaches_both_tools() {
    let dir = tempfile::tempdir().unwrap();
    let mut late = vec![b'x'; 8192];
    late.extend_from_slice(b"\0LATE2\nx\0L again\nno nul here xL\n");
    let m = synthetic_repo(dir.path(), &[("late_nul.txt", &late)]);
    let reference = Reference::new(&m);
    let index_dir = dir.path().join("index");
    std::fs::create_dir_all(&index_dir).unwrap();
    let mut rg = RgOracle::legacy_d2();
    rg.index(&m, &index_dir).unwrap();
    let mut grep = GrepOracle::legacy_d2();
    grep.open(&m, &index_dir).unwrap();
    for (pattern, is_regex, case_sensitive) in [
        ("x\0L", false, true),
        ("X\0l", false, false),
        ("x\0L", true, true),
        ("\\\\\0", false, true),
    ] {
        let q = query(
            "nul",
            QueryClass::C1,
            pattern,
            is_regex,
            case_sensitive,
            None,
        );
        let truth = reference.search(&q);
        let a = run(&rg, &q);
        let b = run(&grep, &q);
        assert_eq!(a, truth, "rg {pattern:?}");
        assert_eq!(b, truth, "grep {pattern:?}");
        if pattern != "\\\\\0" {
            assert_eq!(truth.len(), 2, "{pattern:?}");
        }
    }
}

/// A seeded property check of the PCRE2 translation, in particular of the
/// leading-repetition reduction (`X{n,m}S` → `X{n}S` at the start of a
/// pattern or of a leading group or branch): random patterns with
/// repetitions, groups, alternations, anchors and word boundaries over a
/// small alphabet must give grep exactly the reference matcher's lines.
#[test]
fn random_patterns_agree_with_the_reference() {
    let mut state: u64 = 0x5eed_1234_abcd_0001;
    let mut next = move |n: u64| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) % n
    };
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    for f in 0..4 {
        let mut content = Vec::new();
        for _ in 0..60 {
            for _ in 0..next(14) {
                content.push(b"abcab c"[next(7) as usize]);
            }
            content.push(b'\n');
        }
        files.push((format!("f{f}.txt"), content));
    }
    let refs: Vec<(&str, &[u8])> = files.iter().map(|(p, c)| (p.as_str(), &c[..])).collect();
    let dir = tempfile::tempdir().unwrap();
    let m = synthetic_repo(dir.path(), &refs);
    let index_dir = dir.path().join("index");
    std::fs::create_dir_all(&index_dir).unwrap();
    let mut grep = GrepOracle::legacy_d2();
    grep.index(&m, &index_dir).unwrap();
    let reference = Reference::new(&m);

    const ATOMS: &[&str] = &["a", "b", "c", "ab", "(?:a|bc)", "[ab]", ".", "(ab|ba)", " "];
    const QUANTS: &[&str] = &["", "", "*", "+", "?", "{2}", "{1,3}", "{2,}", "+?", "*?"];
    let atom = |next: &mut dyn FnMut(u64) -> u64| {
        let a = ATOMS[next(ATOMS.len() as u64) as usize];
        let quant = QUANTS[next(QUANTS.len() as u64) as usize];
        if quant.is_empty() || a.len() == 1 || a.starts_with(['(', '[']) {
            format!("{a}{quant}")
        } else {
            format!("(?:{a}){quant}")
        }
    };
    let mut checked = 0;
    let mut failures = Vec::new();
    for i in 0..400 {
        let mut pat = String::new();
        match next(6) {
            0 => pat.push('^'),
            1 => pat.push_str("\\b"),
            _ => {}
        }
        let branches = 1 + usize::from(next(4) == 0);
        for b in 0..branches {
            if b > 0 {
                pat.push('|');
            }
            if next(5) == 0 {
                pat.push('(');
                for _ in 0..=next(2) {
                    pat.push_str(&atom(&mut next));
                }
                pat.push(')');
                pat.push_str(QUANTS[next(QUANTS.len() as u64) as usize]);
            }
            for _ in 0..=next(3) {
                pat.push_str(&atom(&mut next));
            }
        }
        if next(5) == 0 {
            pat.push('$');
        }
        let q = lanternfish_core::Query {
            id: format!("R{i:03}"),
            class: QueryClass::C7,
            pattern: pat.clone(),
            is_regex: true,
            case_sensitive: next(4) != 0,
            filters: Default::default(),
            k: None,
        };
        if q.validate().is_err() {
            continue;
        }
        checked += 1;
        let got = run(&grep, &q);
        let want = reference.search(&q);
        if got != want {
            failures.push(format!(
                "{pat:?} cs={}: grep {} vs reference {} ({:?})",
                q.case_sensitive,
                got.len(),
                want.len(),
                lanternfish_oracle::pcre::to_pcre2(&q.pattern, !q.case_sensitive)
            ));
        }
    }
    assert!(checked > 200, "{checked}");
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}
