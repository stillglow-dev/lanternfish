//! R124 member-side findings from the evaluator journey
//! (`docs/status/r124-lfrg-member.md`): `lfrg whoami` and the footer's
//! principal and expiry (A11), one mode-aware 401 message (A6), `lfrg
//! setup -` reading a paste (A10), the subcommands in `--help` (P9), the
//! expiry shown as the operator CLI shows it (P3), and next steps on
//! connect errors (P6). Scripted transports only; nothing leaves the
//! process.

mod support;

use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use lanternfish_client::transport::{Reply, Transport, TransportError};
use serde_json::{Value, json};
use support::*;

const TOK: &str = "lfe_Zm9vYmFyYmF6cXV4cXV1eHF1dXhxdXV4cXV1eHF1dXg";
const STATIC: &str = "tok-static-0123456789";
/// 2027-01-12T00:00:00Z: `principal add --until 2027-01-11` (the operator
/// CLI prints `Expires 2027-01-11`, the last day).
const ENDS_MS: u64 = 1_799_712_000_000;

/// Answers `GET /v1/whoami` with `who` and a search with one complete
/// page holding one row; records every URL.
#[derive(Debug)]
struct Fake {
    who: Reply,
    search: Reply,
    urls: Mutex<Vec<String>>,
}

impl Transport for Fake {
    fn request(
        &self,
        method: &str,
        url: &str,
        _headers: &[(&str, String)],
        _body: Option<&[u8]>,
    ) -> Result<Reply, TransportError> {
        self.urls.lock().unwrap().push(format!("{method} {url}"));
        if url.ends_with("/v1/whoami") {
            return Ok(self.who.clone());
        }
        Ok(self.search.clone())
    }
}

fn who(principal: &str, expires_at: Value) -> Reply {
    ok(json!({"principal": principal, "kind": "enrolled", "expires_at": expires_at}))
}

fn page() -> Reply {
    ok(env(vec![row("a.go")], true, None, vec![], None))
}

fn sys_with(fake: Arc<Fake>, token: &str) -> Mem {
    let mut sys = Mem {
        fake: Some(fake),
        ..Mem::default()
    };
    sys.env
        .insert("LANTERNFISH_SERVER".into(), "https://s.example.test".into());
    sys.env.insert("LANTERNFISH_TOKEN".into(), token.into());
    sys
}

fn fake(who: Reply, search: Reply) -> Arc<Fake> {
    Arc::new(Fake {
        who,
        search,
        urls: Mutex::new(vec![]),
    })
}

fn no_token(r: &Ran, t: &str) {
    assert!(!r.out().contains(t), "token on stdout: {}", r.out());
    assert!(!r.err().contains(t), "token on stderr: {}", r.err());
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn last_line(s: &str) -> &str {
    s.lines().last().unwrap_or("")
}

// ------------------------------------------------------------ A11 whoami

#[test]
fn whoami_prints_principal_expiry_and_server() {
    let f = fake(who("eval:jane", json!(ENDS_MS)), page());
    let mut sys = sys_with(f.clone(), TOK);
    let r = lfrg_with(&mut sys, &["whoami"]);
    assert_eq!(r.code, 0, "{}", r.err());
    let out = r.out();
    assert!(out.contains("server: https://s.example.test"), "{out}");
    assert!(out.contains("principal: eval:jane (enrolled)"), "{out}");
    // P3: the operator CLI's date (the last day), and the instant.
    assert!(
        out.contains("expires: 2027-01-11 (the last day, UTC; access ends 2027-01-12T00:00:00Z)"),
        "{out}"
    );
    assert_eq!(
        *f.urls.lock().unwrap(),
        vec!["GET https://s.example.test/v1/whoami".to_string()]
    );
    no_token(&r, TOK);
    // An enrolled token's lines, byte for byte, with or without the
    // server's `token_expires_at` (null for an enrolled token).
    let want = "server: https://s.example.test\nprincipal: eval:jane (enrolled)\n\
                expires: 2027-01-11 (the last day, UTC; access ends 2027-01-12T00:00:00Z)\n";
    assert_eq!(out, want);
    let f = fake(
        ok(
            json!({"principal": "eval:jane", "kind": "enrolled", "expires_at": ENDS_MS,
                  "token_expires_at": null}),
        ),
        page(),
    );
    let r = lfrg_with(&mut sys_with(f, TOK), &["whoami"]);
    assert_eq!(r.code, 0, "{}", r.err());
    assert_eq!(r.out(), want);
}

/// An identity provider's access token (OIDC) has an expiry of its own,
/// `token_expires_at`: `whoami` prints that instant, never "never", and
/// no warning to ask the operator (the operator cannot extend it).
#[test]
fn whoami_shows_an_identity_provider_tokens_expiry() {
    let f = fake(
        ok(
            json!({"principal": "oidc:alice", "kind": "user", "expires_at": null,
                  "token_expires_at": ENDS_MS + 300_000}),
        ),
        page(),
    );
    let r = lfrg_with(&mut sys_with(f, STATIC), &["whoami"]);
    assert_eq!(r.code, 0, "{}", r.err());
    assert_eq!(
        r.out(),
        "server: https://s.example.test\nprincipal: oidc:alice (user)\n\
         expires: 2027-01-12T00:05:00Z\n"
    );
    assert_eq!(r.err(), "");
    // Ending within minutes is no reason to ask the operator either.
    let soon = now_ms() + 60_000;
    let f = fake(
        ok(
            json!({"principal": "oidc:alice", "kind": "user", "expires_at": null,
                  "token_expires_at": soon}),
        ),
        page(),
    );
    let r = lfrg_with(&mut sys_with(f, STATIC), &["whoami"]);
    assert_eq!(r.code, 0, "{}", r.err());
    assert!(!r.out().contains("never"), "{}", r.out());
    assert_eq!(r.err(), "");
}

#[test]
fn whoami_null_expiry_escaping_and_refusals() {
    // A config principal: no expiry.
    let f = fake(
        ok(json!({"principal": "alice\u{1b}[31m", "kind": "user", "expires_at": null})),
        page(),
    );
    let r = lfrg_with(&mut sys_with(f, STATIC), &["whoami"]);
    assert_eq!(r.code, 0, "{}", r.err());
    assert!(r.out().contains("expires: never"), "{}", r.out());
    assert!(!r.out().contains('\u{1b}'), "escaped: {:?}", r.out());

    // Refused: the one 401 message (A6), exit 2.
    let f = fake(status(401, json!({}), vec![]), page());
    let r = lfrg_with(&mut sys_with(f, TOK), &["whoami"]);
    assert_eq!(r.code, 2);
    assert!(r.err().contains("revoked or has expired"), "{}", r.err());
    assert!(!r.err().contains("lfrg login"), "{}", r.err());
    no_token(&r, TOK);

    // A 403 that is not forbidden_host is a policy answer: it does not
    // claim the token was revoked or expired (R124 L-2).
    let f = fake(status(403, json!({}), vec![]), page());
    let r = lfrg_with(&mut sys_with(f, TOK), &["whoami"]);
    assert_eq!(r.code, 2);
    assert!(r.err().contains("(403)"), "{}", r.err());
    assert!(!r.err().contains("has expired;"), "{}", r.err());
    assert!(!r.err().contains("lfrg login"), "{}", r.err());
    no_token(&r, TOK);

    // An older server without the endpoint.
    let f = fake(status(404, json!({}), vec![]), page());
    let r = lfrg_with(&mut sys_with(f, TOK), &["whoami"]);
    assert_eq!(r.code, 2);
    assert!(r.err().contains("no /v1/whoami"), "{}", r.err());

    // Its own help, not search's.
    let r = lfrg("https://s.example.test", TOK, false, &["whoami", "--help"]);
    assert_eq!(r.code, 0);
    assert!(r.out().contains("lfrg whoami"), "{}", r.out());
    assert!(!r.out().contains("--fixed-strings"), "{}", r.out());
}

#[test]
fn footer_shows_principal_and_expiry_for_an_enrolled_token() {
    let f = fake(who("eval:jane", json!(ENDS_MS)), page());
    let mut sys = sys_with(f.clone(), TOK);
    let r = lfrg_with(&mut sys, &["hit"]);
    assert_eq!(r.code, 0, "{}", r.err());
    let footer = last_line(&r.err()).to_string();
    assert!(footer.starts_with("lfrg: complete"), "{footer}");
    assert!(
        footer.ends_with(" · as eval:jane, expires 2027-01-11"),
        "{footer}"
    );
    assert!(!r.err().contains("warning"), "{}", r.err());
    no_token(&r, TOK);

    // --no-footer on a complete answer: no footer, so no whoami request.
    let f = fake(who("eval:jane", json!(ENDS_MS)), page());
    let r = lfrg_with(&mut sys_with(f.clone(), TOK), &["--no-footer", "hit"]);
    assert_eq!(r.code, 0);
    assert!(
        f.urls.lock().unwrap().iter().all(|u| !u.contains("whoami")),
        "{:?}",
        f.urls
    );

    // Any other token: the footer and the requests are as before.
    let f = fake(who("alice", Value::Null), page());
    let r = lfrg_with(&mut sys_with(f.clone(), STATIC), &["hit"]);
    assert_eq!(r.code, 0);
    assert!(!last_line(&r.err()).contains(" · as "), "{}", r.err());
    assert!(f.urls.lock().unwrap().iter().all(|u| !u.contains("whoami")));

    // whoami failing never changes the answer.
    let f = fake(status(500, json!({}), vec![]), page());
    let r = lfrg_with(&mut sys_with(f, TOK), &["hit"]);
    assert_eq!(r.code, 0, "{}", r.err());
    assert!(last_line(&r.err()).starts_with("lfrg: complete"));
}

#[test]
fn footer_warns_when_access_ends_within_three_days() {
    let soon = now_ms() + 2 * 86_400_000;
    let f = fake(who("eval:jane", json!(soon)), page());
    let r = lfrg_with(&mut sys_with(f, TOK), &["hit"]);
    assert_eq!(r.code, 0, "{}", r.err());
    let err = r.err();
    let lines: Vec<&str> = err.lines().collect();
    let n = lines.len();
    assert!(n >= 2, "{err}");
    assert!(
        lines[n - 2].starts_with("lfrg: warning: your access as eval:jane ends "),
        "{err}"
    );
    assert!(lines[n - 2].contains("ask your operator"), "{err}");
    assert!(lines[n - 1].starts_with("lfrg: complete"), "{err}");

    // Incomplete answers carry it too, before their footer.
    let f = fake(
        who("eval:jane", json!(soon)),
        ok(env(
            vec![row("a.go")],
            false,
            Some(json!({"kind": "budget"})),
            vec![],
            None,
        )),
    );
    let r = lfrg_with(&mut sys_with(f, TOK), &["hit"]);
    assert_eq!(r.code, 3);
    let err = r.err();
    assert!(last_line(&err).starts_with("lfrg: INCOMPLETE"), "{err}");
    assert!(
        last_line(&err).contains(" · as eval:jane, expires "),
        "{err}"
    );
    assert!(
        err.contains("lfrg: warning: your access as eval:jane"),
        "{err}"
    );

    // Four days away: no warning.
    let later = now_ms() + 4 * 86_400_000;
    let f = fake(who("eval:jane", json!(later)), page());
    let r = lfrg_with(&mut sys_with(f, TOK), &["hit"]);
    assert!(!r.err().contains("warning"), "{}", r.err());
}

// ------------------------------------------------------------ A6 401s

/// One message in search, `lfrg mcp` and setup's check: for an enrolled
/// token it names revocation or expiry and the operator, never `lfrg
/// login`.
#[test]
fn a_401_for_an_enrolled_token_is_one_message_without_login_advice() {
    let want = "the server refused the token (401): your access was revoked or has expired; ask your operator for a new line";
    let f = fake(page(), status(401, json!({}), vec![]));
    let r = lfrg_with(&mut sys_with(f, TOK), &["hit"]);
    assert_eq!(r.code, 2);
    assert!(r.err().contains(want), "search: {}", r.err());
    assert!(!r.err().contains("lfrg login"), "search: {}", r.err());
    no_token(&r, TOK);

    let f = fake(page(), status(401, json!({}), vec![]));
    let mut sys = sys_with(f, TOK);
    sys.input = std::io::Cursor::new(
        br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}
"#
        .to_vec(),
    );
    let r = lfrg_with(&mut sys, &["mcp"]);
    assert!(r.err().contains(want), "mcp: {}", r.err());
    assert!(!r.err().contains("lfrg login"), "mcp: {}", r.err());
    assert!(r.out().contains(want), "mcp reply: {}", r.out());
    no_token(&r, TOK);

    // Another static token: no enrolled-token advice, still one shape.
    let f = fake(page(), status(401, json!({}), vec![]));
    let r = lfrg_with(&mut sys_with(f, STATIC), &["hit"]);
    assert_eq!(r.code, 2);
    assert!(
        r.err().contains("the server refused the token (401):"),
        "{}",
        r.err()
    );
    assert!(!r.err().contains("new line"), "{}", r.err());
}

// ------------------------------------------------------------ A10 setup -

fn setup_dash(input: &str, input_tty: bool) -> Ran {
    let dir = tmp();
    let mut sys = Mem {
        input: std::io::Cursor::new(input.as_bytes().to_vec()),
        input_tty,
        ..Mem::default()
    };
    sys.env.insert(
        "XDG_CONFIG_HOME".into(),
        config_home(dir.path()).display().to_string(),
    );
    lfrg_with(&mut sys, &["setup", "-"])
}

/// A bundle for a port nothing listens on: parsing passes, the connection
/// fails, and the error says what to try (P6).
fn closed_bundle() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    drop(l);
    format!("lfe1:127.0.0.1:{port}:sha256/{}:{TOK}", "ab".repeat(32))
}

#[test]
fn setup_dash_skips_leading_blank_lines_and_prompts_on_a_terminal() {
    let b = closed_bundle();
    // Leading blank lines and spaces before the printed line: parsed (the
    // refusal is the connection's, not the format's).
    for input in [
        format!("\n\n  lfrg setup '{b}'\n"),
        format!("\r\n \t\n{b}\n"),
    ] {
        let r = setup_dash(&input, false);
        assert_eq!(r.code, 2);
        assert!(!r.err().contains("lfe1:"), "{}", r.err());
        assert!(r.err().contains("cannot connect"), "{}", r.err());
        no_token(&r, TOK);
        // No prompt on a pipe.
        assert!(!r.err().contains("Paste"), "{}", r.err());
    }
    let r = setup_dash(&format!("{b}\n"), true);
    assert!(
        r.err().starts_with("Paste the line your operator sent"),
        "{}",
        r.err()
    );
    assert!(r.out().is_empty(), "the prompt is on stderr: {}", r.out());
}

#[test]
fn setup_dash_refusals_are_specific_and_never_echo() {
    let p = "ab".repeat(32);
    let bare = format!("lfe1:h.example:1:sha256/{p}:{TOK}");
    for (input, want) in [
        ("".to_string(), "nothing was pasted"),
        ("\n\n   \n".to_string(), "nothing was pasted"),
        (format!("{TOK}\n"), "only the token"),
        (format!("lfrg setup {bare}\n"), "without its quotes"),
        (format!("lfrg setup \"{bare}\"\n"), "without its quotes"),
        (format!("$ lfrg setup '{bare}'\n"), "text before"),
        ("hello\n".to_string(), "does not start with lfe1:"),
    ] {
        let r = setup_dash(&input, false);
        assert_eq!(r.code, 2, "{input:?}");
        assert!(r.err().contains(want), "{input:?}: {}", r.err());
        no_token(&r, TOK);
        assert!(!r.err().contains(&p[..16]), "{}", r.err());
    }
}

// ------------------------------------------------------------ P6

#[test]
fn connect_errors_name_a_next_step() {
    let r = lfrg(
        "https://s.example.test",
        TOK,
        false,
        &["setup", &closed_bundle()],
    );
    assert_eq!(r.code, 2);
    let err = r.err();
    assert!(
        err.contains("cannot connect to https://127.0.0.1:"),
        "{err}"
    );
    assert!(err.contains("nothing was saved"), "{err}");
    assert!(err.contains("ask your operator"), "{err}");
    no_token(&r, TOK);
}

// ------------------------------------------------------------ P9 help

#[test]
fn help_lists_the_subcommands() {
    for args in [&["--help"][..], &["-h"], &["hello", "--help"]] {
        let r = lfrg("https://s.example.test", TOK, false, args);
        assert_eq!(r.code, 0, "{args:?}");
        let out = r.out();
        for c in ["lfrg setup -", "lfrg whoami", "lfrg mcp", "lfrg login"] {
            assert!(out.contains(c), "{args:?} lacks {c}: {out}");
        }
    }
}

/// M-1: the real `lfrg` binary, with standard input on a terminal (a pty
/// from `script(1)`), prints the A10 prompt; with a pipe it does not.
/// `Mem` sets `input_is_tty` itself, so only the binary shows whether
/// `RealSys` reports a terminal.
#[cfg(unix)]
#[test]
fn the_real_binary_prompts_for_setup_dash_on_a_terminal() {
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let lfrg = env!("CARGO_BIN_EXE_lfrg");
    let home = tempfile::tempdir().unwrap();
    let run = |cmd: &mut Command| -> String {
        let mut child = cmd
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path())
            .env_remove("LANTERNFISH_TOKEN")
            .env_remove("LANTERNFISH_TOKEN_FILE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn");
        // Not a bundle: refused after one line, before any connection.
        // Stdin stays open until lfrg exits (`script` ends at its EOF).
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(b"not-a-bundle\n").unwrap();
        let end = Instant::now() + Duration::from_secs(30);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() > end {
                let _ = child.kill();
                panic!("lfrg setup - did not finish");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(stdin);
        let o = child.wait_with_output().unwrap();
        format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        )
    };

    // A pty on stdin (and stdout/stderr): `script` runs lfrg on it.
    let mut tty = if cfg!(target_os = "macos") {
        let mut c = Command::new("script");
        c.args(["-q", "/dev/null", lfrg, "setup", "-"]);
        c
    } else {
        let mut c = Command::new("script");
        c.args(["-qec", &format!("'{lfrg}' setup -"), "/dev/null"]);
        c
    };
    let on_tty = run(&mut tty);
    assert!(
        on_tty.contains("Paste the line your operator sent"),
        "no prompt on a terminal: {on_tty}"
    );
    assert!(on_tty.contains("lfe1:"), "{on_tty}");

    // A pipe: no prompt, the same refusal.
    let piped = run(Command::new(lfrg).args(["setup", "-"]));
    assert!(!piped.contains("Paste"), "{piped}");
    assert!(piped.contains("lfe1:"), "{piped}");
}
