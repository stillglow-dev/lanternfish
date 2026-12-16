//! Hostile input (docs/design/nav.md §9.2): every input runs in-process
//! (under a watchdog, so a hang fails the test instead of wedging it) and
//! through the worker; each ends in a recorded status, the two backends
//! agree, and the test process never dies.
//!
//! For each input stopped by a pre-scan, the same input runs again with
//! that limit lifted, to show the next guard (or a clean parse) holds too.
//! `budget_guards_trip` lowers each deterministic budget in turn to show
//! the guard fires and discards everything partial.

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use lanternfish_core::skip::{EntryMode, SkipRules, Verdict};
use lanternfish_nav::{
    Grammar, NavLimits, NavRecord, ParseBackend, ParseItem, Status, WorkerCommand, WorkerConfig,
    extract, parse_all,
};

struct Case {
    name: &'static str,
    grammar: Grammar,
    content: Vec<u8>,
    /// The status under the default limits, if deterministic by design.
    want: Option<Status>,
    /// Limits under which to run it again (the pre-scan lifted).
    lifted: Option<NavLimits>,
}

fn lines_of(unit: &[u8], count: usize, per_line: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(unit.len() * count + count / per_line + 1);
    for i in 0..count {
        v.extend_from_slice(unit);
        if (i + 1) % per_line == 0 {
            v.push(b'\n');
        }
    }
    v
}

fn no_nesting_limit() -> NavLimits {
    NavLimits {
        max_nesting: u32::MAX,
        ..NavLimits::default()
    }
}

fn cases() -> Vec<Case> {
    let mib = 1 << 20;
    let mut v = Vec::new();
    // 1 MiB of `(` (lines of 64, so the nesting pre-scan, not the line
    // limit, is what stops it).
    let mut parens = lines_of(b"(", mib - mib / 65, 64);
    parens.truncate(mib);
    v.push(Case {
        name: "1 MiB of (",
        grammar: Grammar::Rust,
        content: parens,
        want: Some(Status::TooDeep),
        lifted: Some(no_nesting_limit()),
    });
    // 1 MiB of `)`: the nesting pre-scan ignores closers below zero, and the
    // parse is linear, but the ERROR node's run of anonymous tokens would
    // cost the query cursor a quadratic sibling scan (minutes). The
    // sibling-scan budget stops it deterministically.
    let mut closers = lines_of(b")", mib - mib / 65, 64);
    closers.truncate(mib);
    v.push(Case {
        name: "1 MiB of ) (anonymous-run blowup)",
        grammar: Grammar::Rust,
        content: closers,
        want: Some(Status::NodeBudget),
        lifted: None,
    });
    v.push(Case {
        name: "100k nested {",
        grammar: Grammar::C,
        content: lines_of(b"{", 100_000, 80),
        want: Some(Status::TooDeep),
        lifted: Some(no_nesting_limit()),
    });
    let mut line = vec![b'a'; mib];
    line[0] = b'x';
    v.push(Case {
        name: "one 1 MiB line",
        grammar: Grammar::JavaScript,
        content: line,
        want: Some(Status::LongLines),
        lifted: Some(NavLimits {
            max_line_bytes: u32::MAX,
            ..NavLimits::default()
        }),
    });
    for (g, unterminated) in [
        (Grammar::Rust, &b"fn a() {}\nlet s = \"abc\n"[..]),
        (Grammar::Rust, b"fn a() {}\n/* never closed\n"),
        (Grammar::Rust, b"fn a() {}\nlet r = r##\"raw never closed\n"),
        (Grammar::Go, b"package p\nvar s = `raw never closed\n"),
        (Grammar::Java, b"class A { String s = \"\"\"\ntext block\n"),
        (Grammar::JavaScript, b"function a() {}\nlet t = `abc ${ x\n"),
        (Grammar::TypeScript, b"function a() {}\n/* never closed\n"),
        (Grammar::Tsx, b"const v = <div>{ \"abc\n"),
        (Grammar::Python, b"def a():\n    \"\"\"never closed\n"),
        (Grammar::C, b"int a;\nchar *s = \"abc\n"),
        (Grammar::Cpp, b"int a;\nauto r = R\"x(raw never closed\n"),
    ] {
        v.push(Case {
            name: "unterminated literal or comment",
            grammar: g,
            content: unterminated.to_vec(),
            want: Some(Status::Ok),
            lifted: None,
        });
    }
    let mut pp = Vec::new();
    for i in 0..10_000 {
        pp.extend_from_slice(format!("#if A{i}\n").as_bytes());
    }
    pp.extend_from_slice(b"int x;\n");
    for _ in 0..10_000 {
        pp.extend_from_slice(b"#endif\n");
    }
    for g in [Grammar::C, Grammar::Cpp] {
        v.push(Case {
            name: "#if nesting 10k deep",
            grammar: g,
            content: pp.clone(),
            want: Some(Status::TooDeep),
            lifted: Some(no_nesting_limit()),
        });
    }
    // Python indent: 1,400 levels is about 1 MiB (the design's 5k levels
    // would be about 12.5 MB, which is `too_large` before any indent
    // counting); the pre-scan stops it at 1,024.
    let mut py = Vec::new();
    for i in 0..1_400 {
        py.extend(std::iter::repeat_n(b' ', i));
        py.extend_from_slice(b"if x:\n");
    }
    py.extend(std::iter::repeat_n(b' ', 1_400));
    py.extend_from_slice(b"pass\n");
    assert!(py.len() <= mib);
    v.push(Case {
        name: "Python indent 1.4k deep",
        grammar: Grammar::Python,
        content: py,
        want: Some(Status::TooDeep),
        lifted: Some(no_nesting_limit()),
    });
    let mut mac = b"fn f() {\n".to_vec();
    mac.extend(lines_of(b"m!(", 2_000, 20));
    mac.extend(lines_of(b")", 2_000, 60));
    mac.extend_from_slice(b";\n}\n");
    v.push(Case {
        name: "Rust macro nesting 2k",
        grammar: Grammar::Rust,
        content: mac,
        want: Some(Status::TooDeep),
        lifted: Some(no_nesting_limit()),
    });
    let mut tpl = b"const x = ".to_vec();
    tpl.extend(lines_of(b"`${", 2_000, 20));
    tpl.extend(lines_of(b"}`", 2_000, 30));
    tpl.extend_from_slice(b";\n");
    v.push(Case {
        name: "template-literal bomb",
        grammar: Grammar::JavaScript,
        content: tpl,
        want: Some(Status::TooDeep),
        lifted: Some(no_nesting_limit()),
    });
    for g in [Grammar::Python, Grammar::C, Grammar::JavaScript] {
        v.push(Case {
            name: "200k one-character identifiers",
            grammar: g,
            content: lines_of(b"a\n", 200_000, usize::MAX),
            want: None, // `ok` or `node_budget`; recorded below
            lifted: None,
        });
    }
    // Query-match pressure: thousands of consecutive comments before a
    // function feed the stock `(comment)* @doc .` patterns.
    let mut docs = lines_of(b"// doc\n", 30_000, usize::MAX);
    docs.extend_from_slice(b"func F() {}\n");
    v.push(Case {
        name: "30k doc comments (query pressure)",
        grammar: Grammar::Go,
        content: [b"package p\n".to_vec(), docs].concat(),
        want: None,
        lifted: None,
    });
    v
}

/// Run `f` on another thread; fail (not hang) after `secs`.
fn watchdog<T: Send + 'static>(
    secs: u64,
    what: String,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(secs))
        .unwrap_or_else(|_| panic!("in-process extraction hung: {what}"))
}

fn worker() -> ParseBackend {
    let mut c = WorkerConfig::new(WorkerCommand {
        program: PathBuf::from(env!("CARGO_BIN_EXE_lanternfish-nav-worker")),
        args: Vec::new(),
    });
    c.workers = 2;
    c.backstop = Duration::from_secs(60);
    c.test_hook = None;
    ParseBackend::Worker(c)
}

fn run_both(limits: NavLimits, cases: &[(String, Grammar, Vec<u8>)]) -> Vec<NavRecord> {
    let mut in_proc = Vec::new();
    for (name, g, content) in cases {
        let (g, content) = (*g, content.clone());
        let r = watchdog(300, name.clone(), move || {
            extract(g, &content, &limits).record
        });
        in_proc.push(r);
    }
    let items: Vec<ParseItem<'_>> = cases
        .iter()
        .map(|(_, g, c)| ParseItem {
            grammar: *g,
            content: c,
        })
        .collect();
    let out = parse_all(&worker(), &limits, &items).expect("worker pool");
    for (i, (name, g, c)) in cases.iter().enumerate() {
        out.records[i].validate(c.len() as u64).unwrap();
        assert_eq!(
            out.records[i], in_proc[i],
            "{name} ({g}): worker and in-process differ"
        );
    }
    out.records
}

#[test]
fn hostile_set_is_recorded_and_backends_agree() {
    let cases = cases();
    let plain: Vec<(String, Grammar, Vec<u8>)> = cases
        .iter()
        .map(|c| (c.name.to_string(), c.grammar, c.content.clone()))
        .collect();
    let recs = run_both(NavLimits::default(), &plain);
    for (c, r) in cases.iter().zip(&recs) {
        eprintln!(
            "{:40} {:11} {}",
            c.name,
            c.grammar,
            r.status.reason().unwrap_or("ok")
        );
        if let Some(want) = c.want {
            assert_eq!(r.status, want, "{} ({})", c.name, c.grammar);
        }
        if c.name.starts_with("200k") {
            assert!(
                matches!(r.status, Status::Ok | Status::NodeBudget),
                "{}: {:?}",
                c.name,
                r.status
            );
        }
    }
    // The same inputs with the stopping pre-scan lifted: the parser and the
    // remaining budgets still end each one in a recorded status.
    for c in cases.iter().filter(|c| c.lifted.is_some()) {
        let limits = c.lifted.unwrap();
        let r = run_both(
            limits,
            &[(c.name.to_string(), c.grammar, c.content.clone())],
        );
        eprintln!(
            "{:40} {:11} lifted: {}",
            c.name,
            c.grammar,
            r[0].status.reason().unwrap_or("ok")
        );
        assert_ne!(
            r[0].status,
            c.want.unwrap(),
            "{}: the lift did not apply",
            c.name
        );
    }
}

/// Invalid UTF-8 (lone continuation bytes, overlong forms, 0xFF runs,
/// surrogate encodings) never crashes a grammar, and offsets are byte
/// offsets into the raw input (design F18, both halves).
#[test]
fn invalid_utf8_keeps_byte_offsets() {
    let bad: &[u8] = b"\xff\xfe\x80\x80\xc0\xaf\x00\xed\xa0\x80\xff\xff\xff";
    for (g, pre, post, name) in [
        (
            Grammar::Rust,
            &b"// "[..],
            &b"\nfn after_bad() {}\n"[..],
            "after_bad",
        ),
        (
            Grammar::Go,
            b"package p\n// ",
            b"\nfunc AfterBad() {}\n",
            "AfterBad",
        ),
        (Grammar::Java, b"// ", b"\nclass AfterBad {}\n", "AfterBad"),
        (
            Grammar::JavaScript,
            b"// ",
            b"\nfunction afterBad() {}\n",
            "afterBad",
        ),
        (
            Grammar::TypeScript,
            b"// ",
            b"\nfunction afterBad(): void {}\n",
            "afterBad",
        ),
        (
            Grammar::Tsx,
            b"// ",
            b"\nfunction afterBad() {}\n",
            "afterBad",
        ),
        (
            Grammar::Python,
            b"# ",
            b"\ndef after_bad():\n    pass\n",
            "after_bad",
        ),
        (
            Grammar::C,
            b"/* ",
            b" */\nint after_bad(void) { return 0; }\n",
            "after_bad",
        ),
        (
            Grammar::Cpp,
            b"// ",
            b"\nint after_bad() { return 0; }\n",
            "after_bad",
        ),
    ] {
        let content = [pre, bad, post].concat();
        let r = extract(g, &content, &NavLimits::default()).record;
        r.validate(content.len() as u64).unwrap();
        assert_eq!(r.status, Status::Ok, "{g}");
        let found = r
            .defs
            .iter()
            .any(|d| &content[d.start as usize..(d.start + d.len) as usize] == name.as_bytes());
        assert!(found, "{g}: {name} not at its byte offset: {:?}", r.defs);
    }
}

/// NUL-laden text that the shared skip rules still index (the NULs sit
/// after the 8 KiB binary probe) is parsed and recorded, never fatal.
#[test]
fn nul_laden_text_that_passes_skip_rules() {
    let mut content = lines_of(b"fn ok() {}\n", 1_000, usize::MAX);
    assert!(content.len() > 8192);
    for i in 0..5_000 {
        content.extend_from_slice(if i % 3 == 0 {
            b"\0\0x\0"
        } else {
            b"fn n() {}\0\n"
        });
    }
    let v = SkipRules::LEGACY_D2.classify(
        EntryMode::Regular,
        content.len() as u64,
        b"src/nul.rs",
        &content,
    );
    assert_eq!(v, Verdict::Index, "the fixture must pass the skip rules");
    let cases = [
        ("NUL-laden".to_string(), Grammar::Rust, content.clone()),
        ("NUL-laden".to_string(), Grammar::C, content),
    ];
    let recs = run_both(NavLimits::default(), &cases);
    for r in recs {
        assert_eq!(r.status, Status::Ok);
    }
}

/// Each deterministic budget, lowered, fires and discards every partial
/// result (the record keeps no defs).
#[test]
fn budget_guards_trip() {
    let golden =
        std::fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/rust/defs.rs"))
            .unwrap();
    let big: Vec<u8> = golden.repeat(40);
    let base = NavLimits::default();
    assert_eq!(
        extract(Grammar::Rust, &big, &base).record.status,
        Status::Ok
    );
    let parse = NavLimits {
        parse_callbacks_floor: 1,
        parse_bytes_per_callback: u64::MAX,
        ..base
    };
    let nodes = NavLimits {
        nodes_floor: 10,
        nodes_per_kib: 0,
        ..base
    };
    let query = NavLimits {
        query_callbacks_floor: 0,
        query_bytes_per_callback: u64::MAX,
        ..base
    };
    let matches = NavLimits {
        query_match_limit: 1,
        ..base
    };
    let scan = NavLimits {
        scan_floor: 0,
        scan_per_byte: 0,
        ..base
    };
    for (what, limits, want) in [
        ("parse budget", parse, Status::ParseBudget),
        ("node budget", nodes, Status::NodeBudget),
        ("query budget", query, Status::NodeBudget),
        ("match limit", matches, Status::NodeBudget),
        ("sibling-scan budget", scan, Status::NodeBudget),
    ] {
        let ex = extract(Grammar::Rust, &big, &limits);
        assert_eq!(ex.record, NavRecord::failed(want), "{what}");
    }
    // After a cancelled parse the thread's parser is reset and parses the
    // next document normally.
    assert_eq!(
        extract(Grammar::Rust, &golden, &base).record,
        extract(Grammar::Rust, &golden, &base).record
    );
    assert_eq!(
        extract(Grammar::Rust, &golden, &base).record.status,
        Status::Ok
    );
}

/// Bracket-free deep nesting (a unary-operator chain: `!!!!…x`, `****p`,
/// `----y`) passes the bracket pre-scan, the line limit and every budget,
/// and its tree is as deep as the chain is long. Every phase of `extract`
/// must stay linear in such a tree: the sibling-scan guard once cloned a
/// depth-sized cursor stack per sibling list, which took about 10 s for a
/// 40k chain (release) and ran into the worker's wall-clock backstop, a
/// nondeterministic `timeout`. Now each ends in a recorded status well
/// inside the time bounds below (debug build; the bounds are generous so
/// the test is not load-sensitive, the old cost was far above them).
/// Dev-machine timings, non-gating as numbers; fixture-verified only.
#[test]
fn bracket_free_deep_chains_stay_linear() {
    const N: usize = 60_000;
    let chain = |pre: &str, unit: &str, post: &str| -> Vec<u8> {
        let mut v = pre.as_bytes().to_vec();
        v.extend(unit.repeat(N).as_bytes());
        v.extend_from_slice(post.as_bytes());
        v
    };
    // The 1 MiB multi-line form (lines of 64 `!`) once ran past 60 s.
    let mut big = b"fn f() { let a = ".to_vec();
    big.extend(lines_of(b"!", (1 << 20) - (1 << 20) / 65 - 64, 64));
    big.extend_from_slice(b"x; }\n");
    let cases = [
        (Grammar::Rust, big),
        (Grammar::Rust, chain("fn f() { let a = ", "!", "x; }\n")),
        (Grammar::Rust, chain("fn f() { let a = ", "-", "x; }\n")),
        (Grammar::C, chain("int f(int *p) { return ", "*", "p; }\n")),
        (
            Grammar::Cpp,
            chain("int f(int *p) { return ", "*", "p; }\n"),
        ),
        (
            Grammar::Go,
            chain("package p\nfunc f() { _ = ", "-", "x }\n"),
        ),
        (
            Grammar::JavaScript,
            chain("function f() { return ", "!", "x; }\n"),
        ),
        (Grammar::Python, chain("x = ", "-", "y\n")),
    ];
    for (g, content) in cases {
        assert!(content.len() <= 1 << 20, "under max_file_bytes");
        let took_len = content.len();
        let what = format!("{g} unary chain of {took_len} bytes");
        let (r, took) = watchdog(300, what.clone(), move || {
            let t = std::time::Instant::now();
            let r = extract(g, &content, &NavLimits::default()).record;
            (r, t.elapsed())
        });
        eprintln!(
            "{what:40} {:11} {:?}",
            r.status.reason().unwrap_or("ok"),
            took
        );
        assert!(!matches!(r.status, Status::Timeout { .. }), "{what}");
        // The old code: about 20 s (debug) for a 60k chain, more than 60 s
        // (release) for the 1 MiB one; now about 0.3 s and 5 s (debug).
        let bound = Duration::from_secs(if took_len > 64 << 10 { 60 } else { 10 });
        assert!(took < bound, "{what}: {took:?}, not linear in tree depth");
    }
}
