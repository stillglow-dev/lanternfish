//! The Claude Code plugin's server starts as its manifest says
//! (`docs/agents/.claude-plugin/plugin.json`, `mcpServers.lanternfish`), and
//! so does the Gemini CLI extension's (`docs/agents/gemini-extension.json`).
//!
//! The command and the arguments are read from the manifest, never copied
//! here. The program is the built `lfrg`, found through a `PATH` that
//! holds one link to it, and it talks to a real server over a fixture
//! index on loopback. Its environment is `PATH`, an empty `HOME` and, where
//! it is set up, `XDG_CONFIG_HOME`: what a client that starts stdio servers
//! gives it at the least.
//!
//! Both pipes are read on threads of their own and every wait has a
//! deadline. After it the child is killed and the test fails with what was
//! read so far.

mod support;

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use lanternfish_client::EXIT_ERROR;
use lanternfish_client::mcp::code;
use lanternfish_server::tools::TOOL_NAMES;
use serde_json::{Value, json};
use support::*;

/// How long one wait may take.
const DEADLINE: Duration = Duration::from_secs(60);

const MANIFEST: &str = "docs/agents/.claude-plugin/plugin.json";
/// The same directory as a Gemini CLI extension.
const GEMINI: &str = "docs/agents/gemini-extension.json";
const README: &str = "docs/agents/README.md";

fn repo_file(rel: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(rel);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

/// `command` and `args` of `mcpServers.lanternfish` in the manifest `file`.
fn manifest_entry(file: &str) -> (String, Vec<String>) {
    let v: Value = serde_json::from_str(&repo_file(file)).expect(file);
    let entry = v["mcpServers"]["lanternfish"]
        .as_object()
        .expect("mcpServers.lanternfish");
    // This test gives the child nothing else of the entry: a new key (an
    // `env`, a `cwd`) must be given here too before it can pass.
    let keys: Vec<&str> = entry.keys().map(String::as_str).collect();
    assert_eq!(keys, ["args", "command"], "{file}");
    let command = entry["command"].as_str().expect("command").to_string();
    let args = entry["args"].as_array().expect("args");
    let args = args
        .iter()
        .map(|a| a.as_str().expect("an argument").to_string())
        .collect();
    (command, args)
}

/// A real server over one repository that alice can read.
fn server() -> String {
    let dir = tmp();
    let spec: Vec<RepoSpec> = vec![(
        "h/acme/alpha",
        "main",
        vec![("main", vec![("src/a.go", b"func Needle() {}\n".to_vec())])],
    )];
    let m = make_corpus(&dir.path().join("a"), &spec);
    let snap = build_index(&m, &dir.path().join("idx"));
    let vis = visibility(json!({"principals": {"alice": ["h/acme/*"]}}));
    let url = serve(core(&snap, vis), Default::default());
    till_exit(dir);
    url
}

/// A directory that holds one entry: `lfrg`, a link to the built binary.
fn path_dir(root: &Path) -> PathBuf {
    let bin = root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_lfrg"), bin.join("lfrg")).unwrap();
    bin
}

/// A config home whose `client.toml` names `server` and a token file.
fn config_for(root: &Path, server: &str, token: &str) -> PathBuf {
    config_at(config_home(root), server, token)
}

/// The same with `home` as the config home.
fn config_at(home: PathBuf, server: &str, token: &str) -> PathBuf {
    let dir = home.join("lanternfish");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("token");
    std::fs::write(&file, format!("{token}\n")).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(
        dir.join("client.toml"),
        format!(
            "server = \"{server}\"\ntoken_file = \"{}\"\n",
            file.display()
        ),
    )
    .unwrap();
    home
}

/// The plugin's server as a child, with both pipes read as they fill.
struct Started {
    child: Child,
    stdin: Option<ChildStdin>,
    /// `(is stderr, bytes)`; `None` is the end of that pipe.
    rx: Receiver<(bool, Option<Vec<u8>>)>,
    out: Vec<u8>,
    err: Vec<u8>,
    /// Pipes that have not ended.
    open: u8,
}

fn pump(mut from: impl Read + Send + 'static, is_err: bool) -> Receiver<(bool, Option<Vec<u8>>)> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            let got = match from.read(&mut buf) {
                Ok(0) | Err(_) => None,
                Ok(n) => Some(buf[..n].to_vec()),
            };
            let end = got.is_none();
            if tx.send((is_err, got)).is_err() || end {
                return;
            }
        }
    });
    rx
}

impl Started {
    /// Start what the manifest says. The environment is `PATH`, `HOME` and
    /// `XDG_CONFIG_HOME` when given, and nothing else.
    fn new(root: &Path, config: Option<&Path>) -> Started {
        Started::from(MANIFEST, root, config)
    }

    /// Start what the manifest `file` says.
    fn from(file: &str, root: &Path, config: Option<&Path>) -> Started {
        let (command, args) = manifest_entry(file);
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let mut c = Command::new(&command);
        c.args(&args)
            .env_clear()
            .env("PATH", path_dir(root))
            .env("HOME", &home)
            .current_dir(&home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(x) = config {
            c.env("XDG_CONFIG_HOME", x);
        }
        let mut child = c
            .spawn()
            .unwrap_or_else(|e| panic!("{file}: cannot start {command:?} {args:?}: {e}"));
        let stdin = child.stdin.take();
        let (out, err) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
        // One channel for both pipes: the two readers forward into it.
        let (tx, rx) = channel();
        for part in [pump(out, false), pump(err, true)] {
            let tx = tx.clone();
            std::thread::spawn(move || {
                for m in part {
                    if tx.send(m).is_err() {
                        return;
                    }
                }
            });
        }
        Started {
            child,
            stdin,
            rx,
            out: Vec::new(),
            err: Vec::new(),
            open: 2,
        }
    }

    fn read_so_far(&self) -> String {
        format!(
            "--- stdout so far ---\n{}\n--- stderr so far ---\n{}",
            String::from_utf8_lossy(&self.out),
            String::from_utf8_lossy(&self.err)
        )
    }

    /// Kill the child and fail the test with what was read.
    fn fail(&mut self, why: &str) -> ! {
        let _ = self.child.kill();
        let _ = self.child.wait();
        panic!("{why}\n{}", self.read_so_far());
    }

    /// Take what the readers have, waiting until `by` for more. False when
    /// both pipes have ended.
    fn more(&mut self, by: Instant, waiting_for: &str) -> bool {
        if self.open == 0 {
            return false;
        }
        let left = by.saturating_duration_since(Instant::now());
        match self.rx.recv_timeout(left) {
            Ok((is_err, Some(bytes))) => {
                let to = if is_err { &mut self.err } else { &mut self.out };
                to.extend_from_slice(&bytes);
            }
            Ok((_, None)) => self.open -= 1,
            Err(RecvTimeoutError::Timeout) => {
                self.fail(&format!("no {waiting_for} within {DEADLINE:?}"))
            }
            Err(RecvTimeoutError::Disconnected) => self.open = 0,
        }
        true
    }

    fn send(&mut self, line: &str) -> std::io::Result<()> {
        let stdin = self.stdin.as_mut().expect("stdin is open");
        stdin.write_all(format!("{line}\n").as_bytes())?;
        stdin.flush()
    }

    /// The first `n` lines of stdout, as JSON.
    fn answers(&mut self, n: usize) -> Vec<Value> {
        let by = Instant::now() + DEADLINE;
        let what = format!("line {n} on stdout");
        while self.out.iter().filter(|b| **b == b'\n').count() < n {
            if !self.more(by, &what) {
                self.fail(&format!("the pipes ended before {what}"));
            }
        }
        let text = String::from_utf8_lossy(&self.out).into_owned();
        let parsed: Result<Vec<Value>, _> =
            text.lines().take(n).map(serde_json::from_str).collect();
        match parsed {
            Ok(v) => v,
            Err(e) => self.fail(&format!("stdout is not JSON lines: {e}")),
        }
    }

    /// Close stdin, read both pipes to their end and wait for the exit.
    fn end(&mut self) -> ExitStatus {
        self.stdin = None;
        let by = Instant::now() + DEADLINE;
        while self.more(by, "end of stdout and stderr") {}
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return status,
                Ok(None) if Instant::now() < by => std::thread::sleep(Duration::from_millis(10)),
                Ok(None) => self.fail(&format!("no exit within {DEADLINE:?}")),
                Err(e) => self.fail(&format!("wait: {e}")),
            }
        }
    }
}

impl Drop for Started {
    /// A failed assertion leaves no child behind.
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn holds(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

const INIT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#;
const INITIALIZED: &str = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
const LIST: &str = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;

#[test]
fn the_manifests_command_serves_the_default_tools() {
    let dir = tmp();
    let config = config_for(dir.path(), &server(), ALICE);
    serves_the_default_tools(Started::new(dir.path(), Some(&config)));
}

/// Gemini CLI's documentation says that an extension's server gets `HOME`
/// and `PATH` and not what the shell exported. So the settings are where
/// `lfrg` looks without `XDG_CONFIG_HOME`, under `HOME`, and the child gets
/// those two variables alone.
#[test]
fn the_gemini_manifests_command_serves_the_default_tools() {
    let dir = tmp();
    config_at(dir.path().join("home/.config"), &server(), ALICE);
    serves_the_default_tools(Started::from(GEMINI, dir.path(), None));
}

fn serves_the_default_tools(mut s: Started) {
    for line in [INIT, INITIALIZED, LIST] {
        if let Err(e) = s.send(line) {
            s.fail(&format!("stdin: {e}"));
        }
    }
    let l = s.answers(2);
    let status = s.end();
    let read = s.read_so_far();

    assert_eq!(l[0]["id"], 1, "{read}");
    let init = &l[0]["result"];
    assert!(
        init["protocolVersion"]
            .as_str()
            .is_some_and(|p| !p.is_empty()),
        "{read}"
    );
    assert!(
        init["instructions"]
            .as_str()
            .is_some_and(|i| !i.trim().is_empty()),
        "{read}"
    );
    assert_eq!(l[1]["id"], 2, "{read}");
    let tools = l[1]["result"]["tools"].as_array();
    let names: Vec<&str> = tools
        .unwrap_or_else(|| panic!("no tools\n{read}"))
        .iter()
        .map(|t| t["name"].as_str().expect("a name"))
        .collect();
    let expected: Vec<&str> = TOOL_NAMES.to_vec();
    assert_eq!(names, expected, "{read}");

    // Two requests, two lines: the notification has no answer.
    assert_eq!(s.out.iter().filter(|b| **b == b'\n').count(), 2, "{read}");
    for (name, stream) in [("stdout", &s.out), ("stderr", &s.err)] {
        assert!(!holds(stream, ALICE.as_bytes()), "the token is on {name}");
    }
    assert_eq!(status.code(), Some(0), "{read}");
}

/// Without a `client.toml` the program stops at once: the README's row for
/// `CONNECTION_CLOSED`. Its exit code is `lfrg`'s error code, and stderr
/// has one line, `lfrg: …`, with a cause that the row names.
#[test]
fn without_a_client_config_it_stops_with_one_line() {
    let readme = repo_file(README);
    let row = readme
        .lines()
        .find(|l| l.starts_with("| `CONNECTION_CLOSED"))
        .expect("the README's row for CONNECTION_CLOSED");
    let cause = "no server";
    assert!(row.contains(cause), "{row}");
    assert!(row.contains("`lfrg whoami`"), "{row}");

    // No config home at all, and one that is empty.
    for empty_config in [false, true] {
        let dir = tmp();
        let config = empty_config.then(|| config_home(dir.path()));
        let mut s = Started::new(dir.path(), config.as_deref());
        // It may be gone before it is written to.
        let _ = s.send(INIT);
        let status = s.end();
        let read = s.read_so_far();
        assert_eq!(status.code(), Some(EXIT_ERROR), "{read}");
        assert!(s.out.is_empty(), "{read}");
        let err = String::from_utf8(s.err.clone()).expect("stderr is UTF-8");
        let lines: Vec<&str> = err.lines().collect();
        assert_eq!(lines.len(), 1, "{read}");
        assert!(lines[0].starts_with("lfrg: "), "{read}");
        assert!(lines[0].contains(cause), "{read}");
        assert!(err.ends_with('\n'), "{read}");
    }
}

/// A token that the server refuses (a wrong one in the token file) does not
/// stop the program: the README's last row, "`lfrg` runs, and this is its
/// message". The request is answered with an error whose number and
/// message the row covers, stderr has the message once, the program ends
/// when stdin does, and the token is on neither pipe.
#[test]
fn a_refused_token_is_answered_with_lfrgs_message_and_no_token() {
    const WRONG: &str = "tok-mallory-5550123456";
    let readme = repo_file(README);
    let row = readme
        .lines()
        .find(|l| l.contains("or another number and message"))
        .expect("the README's row for a message of lfrg");
    assert!(row.starts_with("| `-32000: lanternfish: "), "{row}");
    assert!(
        row.contains("`lfrg` runs, and this is its message"),
        "{row}"
    );

    let dir = tmp();
    let config = config_for(dir.path(), &server(), WRONG);
    let mut s = Started::new(dir.path(), Some(&config));
    if let Err(e) = s.send(INIT) {
        s.fail(&format!("stdin: {e}"));
    }
    let l = s.answers(1);
    let status = s.end();
    let read = s.read_so_far();

    assert_eq!(l[0]["id"], 1, "{read}");
    assert!(l[0].get("result").is_none(), "{read}");
    let error = &l[0]["error"];
    assert_eq!(error["code"], code::UNAUTHORIZED, "{read}");
    let message = error["message"].as_str().expect("a message");
    let said = "lanternfish: the server refused the token (401)";
    assert!(message.starts_with(said), "{read}");
    // One request, one line on stdout, and the same message as one line
    // on stderr.
    assert_eq!(s.out.iter().filter(|b| **b == b'\n').count(), 1, "{read}");
    let err = String::from_utf8(s.err.clone()).expect("stderr is UTF-8");
    assert_eq!(err, format!("lfrg mcp: {message}\n"), "{read}");
    for (name, stream) in [("stdout", &s.out), ("stderr", &s.err)] {
        assert!(!holds(stream, WRONG.as_bytes()), "the token is on {name}");
    }
    assert_eq!(status.code(), Some(0), "{read}");
}
