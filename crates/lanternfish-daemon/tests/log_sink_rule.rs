//! The rule of `log_sink/mod.rs`, checked over this crate's test sources:
//! in a test binary where any test reads the process's log (the daemon's
//! held events, a moved fd 2, the operator log's sink), every test takes
//! the sink first, `log_sink::alone()` if it reads the log (itself or
//! through a function of its file), `log_sink::shared()` otherwise. Under
//! nextest each test is a process of its own and a missing lock never
//! shows; under `cargo test` (the Linux tier) the tests are threads of one
//! process, and one test's events reach another's reading.
//!
//! What it does not see: a read inside a macro (a `macro_rules!` body is no
//! function, so a test that uses the macro is not taken for a reader); a
//! reader passed or kept as a function pointer or closure (only a call,
//! `name(`, makes a caller a reader); a name of the log module imported
//! under another (`use ...::log::hold as h;`); modules below `tests/` (only
//! the binaries' roots, `tests/*.rs`, are read).

use std::collections::BTreeSet;
use std::path::Path;

/// What reads the log.
const READS: [&str; 4] = ["log::hold(", "log::take_held(", "dup2(", "oplog::set_sink("];
/// What reads the log when called bare, once a `use` of the log module
/// (`log::` or `oplog::`) brings it in.
const IMPORTED: [&str; 3] = ["hold", "take_held", "set_sink"];
const ALONE: &str = "let _log = log_sink::alone();";
const SHARED: &str = "let _log = log_sink::shared();";

/// `src` with comments, string and character literals blanked (spaces,
/// lines kept), so that braces and words in them are not code.
fn code_only(src: &str) -> String {
    let b = src.as_bytes();
    let mut out = b.to_vec();
    let blank = |out: &mut Vec<u8>, from: usize, to: usize| {
        for c in &mut out[from..to] {
            if *c != b'\n' {
                *c = b' ';
            }
        }
    };
    let mut i = 0;
    while i < b.len() {
        let rest = &b[i..];
        if rest.starts_with(b"//") {
            let end = rest
                .iter()
                .position(|&c| c == b'\n')
                .map_or(b.len(), |p| i + p);
            blank(&mut out, i, end);
            i = end;
        } else if rest.starts_with(b"/*") {
            let (mut depth, mut j) = (0usize, i);
            while j < b.len() {
                if b[j..].starts_with(b"/*") {
                    depth += 1;
                    j += 2;
                } else if b[j..].starts_with(b"*/") {
                    depth -= 1;
                    j += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    j += 1;
                }
            }
            blank(&mut out, i, j);
            i = j;
        } else if (rest.starts_with(b"r#") || rest.starts_with(b"r\""))
            && (i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_'))
        {
            let hashes = rest[1..].iter().take_while(|&&c| c == b'#').count();
            if rest.get(1 + hashes) != Some(&b'"') {
                i += 1;
                continue;
            }
            let mut close = vec![b'"'];
            close.extend(std::iter::repeat_n(b'#', hashes));
            let start = i + 2 + hashes;
            let end = b[start..]
                .windows(close.len())
                .position(|w| w == close.as_slice())
                .map_or(b.len(), |p| start + p + close.len());
            blank(&mut out, i, end);
            i = end;
        } else if b[i] == b'"' {
            let mut j = i + 1;
            while j < b.len() && b[j] != b'"' {
                j += if b[j] == b'\\' { 2 } else { 1 };
            }
            let end = (j + 1).min(b.len());
            blank(&mut out, i, end);
            i = end;
        } else if b[i] == b'\'' {
            // A character literal ('x', '\n', '\''), or a lifetime ('a).
            let end = if rest.get(1) == Some(&b'\\') {
                b[i + 2..]
                    .iter()
                    .skip(1)
                    .position(|&c| c == b'\'')
                    .map(|p| i + 3 + p + 1)
            } else if rest.len() > 2 && rest[2] == b'\'' {
                Some(i + 3)
            } else {
                std::str::from_utf8(rest)
                    .ok()
                    .and_then(|s| s[1..].chars().next())
                    .filter(|c| !c.is_ascii())
                    .and_then(|c| {
                        let n = 1 + c.len_utf8();
                        (rest.get(n) == Some(&b'\'')).then_some(i + n + 1)
                    })
            };
            match end {
                Some(e) => {
                    blank(&mut out, i, e);
                    i = e;
                }
                None => i += 1,
            }
        } else {
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Each function with a body: name, whether `#[test]` (or
/// `#[tokio::test]`) marks it, body. A
/// function inside another's body (a `Drop` impl in a test) is part of
/// that body, not one of its own.
fn functions(code: &str) -> Vec<(String, bool, String)> {
    let b = code.as_bytes();
    let word = |i: usize| i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_');
    let tests: Vec<usize> = code
        .match_indices("#[test]")
        .chain(code.match_indices("#[tokio::test"))
        .map(|(at, _)| at)
        .collect();
    let mut fns = Vec::new();
    let mut outer = 0..0;
    let mut prev = 0;
    let mut i = 0;
    while let Some(p) = code[i..].find("fn ") {
        let at = i + p;
        i = at + 3;
        if at > 0 && word(at - 1) {
            continue;
        }
        let name: String = code[i..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if name.is_empty() {
            continue;
        }
        let Some(open) = code[i..].find(['{', ';']).map(|q| i + q) else {
            break;
        };
        if b[open] == b';' {
            continue;
        }
        let mut depth = 0usize;
        let mut close = b.len();
        for (k, &c) in b.iter().enumerate().skip(open) {
            match c {
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        close = k;
                        break;
                    }
                }
                _ => {}
            }
        }
        if outer.contains(&at) {
            continue;
        }
        outer = open..close;
        // A test attribute between the previous function and this one.
        let test = tests.iter().any(|&t| prev <= t && t < at);
        prev = at;
        fns.push((name, test, code[open + 1..close].to_string()));
    }
    fns
}

/// Whether `text` holds `name` as a word (ending with `end`, if given).
fn has_word(text: &str, name: &str, end: &str) -> bool {
    let w = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let b = text.as_bytes();
    text.match_indices(&format!("{name}{end}")).any(|(at, m)| {
        (at == 0 || !w(b[at - 1]))
            && (!end.is_empty() || b.get(at + m.len()).is_none_or(|&c| !w(c)))
    })
}

/// The names of `IMPORTED` a `use` of the log module brings in.
fn imported(code: &str) -> Vec<&'static str> {
    let uses: Vec<&str> = code
        .split(';')
        .filter(|s| has_word(s, "use", " ") && s.contains("log::"))
        .collect();
    IMPORTED
        .into_iter()
        .filter(|n| {
            uses.iter()
                .any(|u| has_word(u, n, "") || u.contains("log::*"))
        })
        .collect()
}

/// The rule's breaches in one source file.
fn breaches(file: &str, src: &str) -> Vec<String> {
    let code = code_only(src);
    let fns = functions(&code);
    let calls = |body: &str, name: &str| has_word(body, name, "(");
    let bare = imported(&code);
    let mut readers: BTreeSet<&str> = fns
        .iter()
        .filter(|(_, _, body)| {
            READS.iter().any(|r| body.contains(r)) || bare.iter().any(|n| calls(body, n))
        })
        .map(|(n, _, _)| n.as_str())
        .collect();
    loop {
        let more: Vec<&str> = fns
            .iter()
            .filter(|(n, _, body)| {
                !readers.contains(n.as_str()) && readers.iter().any(|r| calls(body, r))
            })
            .map(|(n, _, _)| n.as_str())
            .collect();
        if more.is_empty() {
            break;
        }
        readers.extend(more);
    }
    if readers.is_empty() {
        return vec![];
    }
    let mut out = vec![];
    if !code.lines().any(|l| l.trim() == "mod log_sink;") {
        out.push(format!("{file}: reads the log but has no `mod log_sink;`"));
    }
    for (name, test, body) in &fns {
        if !test {
            continue;
        }
        let first = body.trim_start();
        let want = if readers.contains(name.as_str()) {
            ALONE
        } else {
            SHARED
        };
        if !first.starts_with(want) {
            out.push(format!("{file}: test {name} does not start with `{want}`"));
        }
    }
    out
}

#[test]
fn every_test_of_a_binary_that_reads_the_log_takes_the_sink() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "rs"))
        .collect();
    files.sort();
    let mut checked = 0;
    let mut out = vec![];
    for p in &files {
        let src = std::fs::read_to_string(p).unwrap();
        let name = p.file_name().unwrap().to_string_lossy();
        if READS.iter().any(|r| code_only(&src).contains(r)) {
            checked += 1;
        }
        out.extend(breaches(&name, &src));
    }
    assert!(
        checked >= 4,
        "the readers of the log were not found ({checked} files)"
    );
    assert!(out.is_empty(), "{}", out.join("\n"));
}

/// The checker itself: what it must catch, and what it must not take for
/// code.
#[test]
fn the_rule_catches_a_test_that_reads_without_the_sink_alone() {
    let ok = r#"
mod log_sink;
/// a { brace in a comment
fn held() -> Vec<String> {
    lanternfish_daemon::log::take_held()
}
#[test]
fn reads() {
    let _log = log_sink::alone();
    let s = "}{ dup2( ";
    let c = '{';
    let _: &'static str = s;
    held();
}
#[test]
fn quiet() {
    let _log = log_sink::shared();
    let s = r"oplog::set_sink(";
}
"#;
    assert_eq!(breaches("ok.rs", ok), Vec::<String>::new());
    let through_helper = ok.replace("    let _log = log_sink::alone();\n", "");
    assert_eq!(
        breaches("a.rs", &through_helper),
        ["a.rs: test reads does not start with `let _log = log_sink::alone();`"]
    );
    let shared_reader = ok.replace("log_sink::alone()", "log_sink::shared()");
    assert_eq!(breaches("b.rs", &shared_reader).len(), 1);
    let no_guard = ok.replace("    let _log = log_sink::shared();\n", "");
    assert_eq!(
        breaches("c.rs", &no_guard),
        ["c.rs: test quiet does not start with `let _log = log_sink::shared();`"]
    );
    assert_eq!(
        breaches("d.rs", &ok.replace("mod log_sink;\n", "")),
        ["d.rs: reads the log but has no `mod log_sink;`"]
    );
    let direct =
        "#[test]\nfn t() {\n    lanternfish_server::oplog::set_sink(Box::new(|_| {}));\n}\n";
    assert_eq!(breaches("e.rs", direct).len(), 2);
    // A function inside a test's body is that test's: a `drop` there that
    // moves fd 2 back makes no reader of a test that calls `drop(x)`.
    let inner = "mod log_sink;\n#[test]\nfn a() {\n    let _log = log_sink::alone();\n    struct R;\n    impl Drop for R {\n        fn drop(&mut self) {\n            unsafe { libc::dup2(3, 2) };\n        }\n    }\n}\n#[test]\nfn b() {\n    let _log = log_sink::shared();\n    drop(1);\n}\n";
    assert_eq!(breaches("g.rs", inner), Vec::<String>::new());
    // A read through a name imported from the log module, called bare.
    let imported = "use lanternfish_daemon::log::{hold, take_held};\n#[test]\nfn t() {\n    hold();\n    let _ = take_held();\n}\n";
    assert_eq!(
        breaches("h.rs", imported),
        [
            "h.rs: reads the log but has no `mod log_sink;`",
            "h.rs: test t does not start with `let _log = log_sink::alone();`"
        ]
    );
    // A function of the file's own named like one of them reads nothing.
    let own = "fn hold() {}\n#[test]\nfn t() {\n    hold();\n}\n";
    assert!(breaches("i.rs", own).is_empty());
    // A tokio test is a test: it takes the sink as one does.
    let tokio = ok.replace(
        "#[test]\nfn reads()",
        "#[tokio::test(flavor = \"current_thread\")]\nasync fn reads()",
    );
    assert_eq!(breaches("j.rs", &tokio), Vec::<String>::new());
    assert_eq!(
        breaches(
            "j.rs",
            &tokio.replace("    let _log = log_sink::alone();\n", "")
        ),
        ["j.rs: test reads does not start with `let _log = log_sink::alone();`"]
    );
    // Nothing that reads the log: no rule.
    assert!(breaches("f.rs", "#[test]\nfn t() { let s = \"dup2(\"; }\n").is_empty());
}
