//! The byte-level escaping fixture (design `rg-client.md` §7.1, R13, I5).
//!
//! The table below is the golden: input bytes, the exact pipe output, and
//! the exact `--json` string content, written by hand from the design and
//! not computed from the escaper. It is checked twice: on the escaper
//! itself, and end to end through the real server, with every case in a
//! line of a file whose own name carries an ESC sequence and a bidi
//! override.

mod support;

use lanternfish_client::escape::{Escaper, Mode, REV_OFF, REV_ON};
use lanternfish_client::jsonw;
use serde_json::Value;
use support::*;

/// `(case, input, pipe output, --json string content)`.
const CASES: &[(&str, &str, &str, &str)] = &[
    ("csi", "\x1b[31m", "\\x1b[31m", "\\u001b[31m"),
    (
        "osc52",
        "\x1b]52;c;aGk=\x07",
        "\\x1b]52;c;aGk=\\x07",
        "\\u001b]52;c;aGk=\\u0007",
    ),
    (
        "osc8",
        "\x1b]8;;u\x1b\\",
        "\\x1b]8;;u\\x1b\\",
        "\\u001b]8;;u\\u001b\\\\",
    ),
    ("cr", "ok\rbad", "ok\\x0dbad", "ok\\rbad"),
    ("bs", "a\x08b", "a\\x08b", "a\\bb"),
    ("c1", "\u{9b}31m", "\\x9b31m", "\\u009b31m"),
    ("del", "\x7f", "\\x7f", "\\u007f"),
    ("tab", "\t", "\t", "\\t"),
    ("rlo", "\u{202e}", "\\u{202e}", "\\u202e"),
    ("isolate", "\u{2066}", "\\u{2066}", "\\u2066"),
    ("alm", "\u{061c}", "\\u{061c}", "\\u061c"),
    ("ls", "\u{2028}", "\\u{2028}", "\\u2028"),
    ("zwj", "\u{200d}", "\\u{200d}", "\\u200d"),
    ("bom", "\u{feff}", "\\u{feff}", "\\ufeff"),
    ("tag", "\u{e0001}", "\\u{e0001}", "\\udb40\\udc01"),
    // Review LOW 6: every Unicode Default_Ignorable_Code_Point and the
    // interlinear annotation characters (invisible text an agent reads).
    ("vs16", "\u{fe0f}", "\\u{fe0f}", "\\ufe0f"),
    ("vs-supplement", "\u{e0100}", "\\u{e0100}", "\\udb40\\udd00"),
    ("shy", "\u{ad}", "\\u{00ad}", "\\u00ad"),
    ("cgj", "\u{34f}", "\\u{034f}", "\\u034f"),
    ("hangul-filler", "\u{3164}", "\\u{3164}", "\\u3164"),
    ("mongolian-vs", "\u{180e}", "\\u{180e}", "\\u180e"),
    ("invisible-times", "\u{2062}", "\\u{2062}", "\\u2062"),
    ("annotation", "\u{fff9}", "\\u{fff9}", "\\ufff9"),
    ("beam", "\u{1d173}", "\\u{1d173}", "\\ud834\\udd73"),
    ("shorthand", "\u{1bca0}", "\\u{1bca0}", "\\ud82f\\udca0"),
    ("khmer-inherent", "\u{17b4}", "\\u{17b4}", "\\u17b4"),
    ("hebrew", "של", "של", "של"),
    ("backslash", "\\x1b", "\\x1b", "\\\\x1b"),
    (
        "esc-and-typed",
        "\x1b \\x1b",
        "\\x1b \\x1b",
        "\\u001b \\\\x1b",
    ),
];

/// `(case, terminal output)` for the rows whose terminal form the design
/// spells out: each escape wrapped in reverse video, nothing else changed.
fn tty_cases() -> Vec<(&'static str, String)> {
    vec![
        ("csi", format!("{REV_ON}\\x1b{REV_OFF}[31m")),
        ("rlo", format!("{REV_ON}\\u{{202e}}{REV_OFF}")),
        ("backslash", "\\x1b".to_string()),
        ("esc-and-typed", format!("{REV_ON}\\x1b{REV_OFF} \\x1b")),
    ]
}

/// Bytes no escaped output may hold: C0 but tab and newline, DEL, and the
/// UTF-8 of every display class.
fn forbidden(out: &[u8]) -> Vec<String> {
    let mut bad = Vec::new();
    for (i, &b) in out.iter().enumerate() {
        if (b < 0x20 && b != b'\t' && b != b'\n') || b == 0x7f {
            bad.push(format!("byte {b:#04x} at {i}"));
        }
    }
    for c in String::from_utf8_lossy(out).chars() {
        let u = c as u32;
        if matches!(u, 0x80..=0x9f | 0xad | 0x034f | 0x061c | 0x115f | 0x1160 | 0x17b4 | 0x17b5
            | 0x180b..=0x180f | 0x200b..=0x200f | 0x202a..=0x202e | 0x2060..=0x206f
            | 0x2028 | 0x2029 | 0x3164 | 0xfe00..=0xfe0f | 0xfeff | 0xffa0 | 0xfff0..=0xfffb
            | 0x1bca0..=0x1bca3 | 0x1d173..=0x1d17a | 0xe0000..=0xe0fff)
        {
            bad.push(format!("U+{u:04X}"));
        }
    }
    bad
}

fn json_content(s: &str) -> String {
    let j = jsonw::to_string(&Value::String(s.to_string()));
    j[1..j.len() - 1].to_string()
}

#[test]
fn the_escaper_matches_the_fixture_table() {
    let pipe = Escaper::new(Mode::Pipe);
    for (name, input, want_pipe, want_json) in CASES {
        assert_eq!(pipe.text(input), *want_pipe, "{name}: pipe");
        assert_eq!(pipe.line(input, &[], None), *want_pipe, "{name}: pipe line");
        assert_eq!(json_content(input), *want_json, "{name}: json");
        let back: Value = serde_json::from_str(&format!("\"{want_json}\"")).unwrap();
        assert_eq!(back.as_str().unwrap(), *input, "{name}: json decodes back");
    }
    let tty = Escaper::new(Mode::Tty);
    for (name, want) in tty_cases() {
        let input = CASES.iter().find(|c| c.0 == name).unwrap().1;
        assert_eq!(tty.text(input), want, "{name}: tty");
    }
}

#[test]
fn strict_escapes_backslashes_and_a_trailing_cr_is_a_terminator() {
    assert_eq!(Escaper::new(Mode::Strict).text("\\x1b"), "\\\\x1b");
    assert_eq!(
        Escaper::new(Mode::Strict).text("\x1b \\x1b"),
        "\\x1b \\\\x1b"
    );
    let pipe = Escaper::new(Mode::Pipe);
    assert_eq!(pipe.line("ok\r", &[], None), "ok");
    assert_eq!(pipe.line("ok\r\r", &[], None), "ok\\x0d");
    assert_eq!(
        pipe.text("ok\r"),
        "ok\\x0d",
        "only a line's last CR is dropped"
    );
    assert_eq!(json_content("ok\r\n"), "ok\\r\\n");
}

#[test]
fn colour_wraps_only_escaped_text() {
    use lanternfish_client::escape::MATCH_COLORS;
    let e = Escaper::new(Mode::Tty);
    // The match covers an ESC: the colour wraps the escape's marker, and
    // no raw ESC from the text is ever inside or outside the colour.
    let s = e.line("a\x1bb", &[(1, 3)], Some(&MATCH_COLORS));
    assert_eq!(
        s,
        format!("a\x1b[1;31m{REV_ON}\\x1b{REV_OFF}b\x1b[0m"),
        "{s:?}"
    );
    let stripped = s
        .replace(REV_ON, "")
        .replace(REV_OFF, "")
        .replace("\x1b[1;31m", "")
        .replace("\x1b[0m", "");
    assert!(!stripped.contains('\x1b'), "{stripped:?}");
}

const EVIL_PATH: &str = "src/evil\x1b[31m\u{202e}.txt";

fn hostile_server() -> String {
    let dir = tmp();
    let mut body = String::new();
    for (_, input, _, _) in CASES {
        body.push_str("needle ");
        body.push_str(input);
        body.push('\n');
    }
    body.push_str("needle crlf\r\n");
    let m = make_corpus(
        dir.path(),
        &[(
            "h/acme/hostile",
            "main",
            vec![("main", vec![(EVIL_PATH, body.into_bytes())])],
        )],
    );
    let snap = build_index(&m, &dir.path().join("idx"));
    let vis =
        visibility(serde_json::json!({"principals": {"alice": ["h/acme/*"], "bob": ["h/acme/*"]}}));
    let url = serve(core(&snap, vis), Default::default());
    // The index is open; the directory can go when the process exits.
    till_exit(dir);
    url
}

const EVIL_PREFIX_PIPE: &str = "h/acme/hostile/src/evil\\x1b[31m\\u{202e}.txt";

#[test]
fn end_to_end_pipe_output_is_the_fixture_byte_for_byte() {
    let url = hostile_server();
    let r = lfrg(&url, ALICE, false, &["-n", "needle"]);
    assert_eq!(r.code, 0, "{}", r.err());
    let mut want = String::new();
    for (i, (_, _, pipe, _)) in CASES.iter().enumerate() {
        want.push_str(&format!("{EVIL_PREFIX_PIPE}:{}:needle {pipe}\n", i + 1));
    }
    want.push_str(&format!(
        "{EVIL_PREFIX_PIPE}:{}:needle crlf\n",
        CASES.len() + 1
    ));
    assert_eq!(r.out(), want);
    assert_eq!(forbidden(&r.out), Vec::<String>::new());
    assert_eq!(forbidden(&r.err), Vec::<String>::new());
}

#[test]
fn end_to_end_terminal_output_marks_every_escape() {
    let url = hostile_server();
    let r = lfrg(
        &url,
        ALICE,
        true,
        &["-n", "--no-heading", "--color", "never", "needle"],
    );
    assert_eq!(r.code, 0, "{}", r.err());
    let out = r.out();
    let prefix_tty = format!(
        "h/acme/hostile/src/evil{REV_ON}\\x1b{REV_OFF}[31m{REV_ON}\\u{{202e}}{REV_OFF}.txt"
    );
    for (name, want) in tty_cases() {
        let i = CASES.iter().position(|c| c.0 == name).unwrap() + 1;
        let line = format!("{prefix_tty}:{i}:needle {want}\n");
        assert!(out.contains(&line), "{name}: want {line:?} in\n{out:?}");
    }
    // Every ESC byte on a terminal belongs to the client's own markers.
    let stripped = out.replace(REV_ON, "").replace(REV_OFF, "");
    assert_eq!(forbidden(stripped.as_bytes()), Vec::<String>::new());
}

#[test]
fn end_to_end_json_is_exact_and_inert() {
    let url = hostile_server();
    let r = lfrg(&url, ALICE, false, &["--json", "needle"]);
    assert_eq!(r.code, 0, "{}", r.err());
    assert_eq!(forbidden(&r.out), Vec::<String>::new());
    let mut texts = Vec::new();
    let mut path = None;
    for line in r.out().lines() {
        let v: Value = serde_json::from_str(line).unwrap();
        if v["type"] == "match" {
            texts.push(v["data"]["lines"]["text"].as_str().unwrap().to_string());
            path = v["data"]["lanternfish"]["path"]
                .as_str()
                .map(str::to_string)
                .or(path);
        }
        if v["type"] == "begin" {
            path = v["data"]["lanternfish"]["path"]
                .as_str()
                .map(str::to_string);
        }
    }
    assert_eq!(path.as_deref(), Some(EVIL_PATH));
    let mut want: Vec<String> = CASES
        .iter()
        .map(|(_, input, _, _)| format!("needle {input}\n"))
        .collect();
    want.push("needle crlf\r\n".to_string());
    assert_eq!(texts, want);
    for (name, _, _, j) in CASES {
        assert!(
            r.out().contains(&format!("needle {j}\\n\"")),
            "{name}: {j} not in the JSON"
        );
    }
}

/// R13's positive control: the scan above must catch unescaped output, or
/// the tests prove nothing. `--raw` writes the server's text as it is.
#[test]
fn the_forbidden_byte_scan_catches_raw_output() {
    let url = hostile_server();
    let r = lfrg(&url, ALICE, false, &["--raw", "-n", "needle"]);
    assert_eq!(r.code, 0, "{}", r.err());
    assert!(!forbidden(&r.out).is_empty());
    // And `--raw` is refused on a terminal.
    let r = lfrg(&url, ALICE, true, &["--raw", "needle"]);
    assert_eq!(r.code, 2);
    assert!(r.out.is_empty());
}
