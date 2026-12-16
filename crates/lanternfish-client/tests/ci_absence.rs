//! R103: the CI absence and ratchet recipe, `scripts/lf-ci-check.sh`
//! (operator guide §3.4, "CI checks: absence and ratchets"), run as a CI
//! job would run it: `sh`, the real `lfrg` binary, `curl` and `jq`, against
//! the real server router on `127.0.0.1:0` (the in-process stand of
//! `support`; no Docker, no `LANTERNFISH_DATA`, nothing leaves loopback).
//!
//! The script's exit codes: 0 pass, 1 found or the count rose,
//! 2 incomplete, 3 any other failure. Both forms (`lfrg` and `api`) are run
//! on every case:
//!
//! 1. **Absent** (complete, no match): pass.
//! 2. **Present**: fail (1).
//! 3. **Held**: a repo in scope is held and not served, and nothing that is
//!    served matches. The search is not complete, so the check fails as
//!    incomplete (2) and never passes. A naive recipe ("fail if lfrg finds
//!    something", "fail if MatchCount > 0") passes here: that run is part of
//!    the test, so the fixture keeps the trap armed.
//!
//! Plus: hidden equals absent (a match only in a repo the CI token cannot
//! see passes, byte for byte like a pattern that is nowhere), the ratchet
//! (equal, fell, rose, held, a bad file), and fail-closed plumbing (a bad
//! token, no server, no `lfrg`).

mod support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::http::HttpConfig;
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::IndexSnapshot;
use lanternfish_server::visibility::{
    HeldWhy, PendingView, RefSetVisibility, RepoHeld, Visibility, VisibleView,
};
use support::*;

/// Matches nowhere.
const NOWHERE: &str = "RemovedApiCall";
/// Two lines on beta's default branch.
const PRESENT: &str = "LegacyAuthClient";
/// Only in `h/acme/secret`, which bob (the CI token) cannot see. Same
/// length as [`NOWHERE`], so the two runs can be compared byte for byte.
const HIDDEN: &str = "HiddenNeedleX1";
const NOWHERE2: &str = "AbsentNeedleX1";
/// The held repo: in the CI token's scope, not served.
const HELD: &str = "h/acme/held";

fn spec() -> Vec<RepoSpec> {
    vec![
        (
            "h/acme/alpha",
            "main",
            vec![("main", vec![("src/a.go", b"func New() {}\n".to_vec())])],
        ),
        (
            "h/acme/beta",
            "main",
            vec![(
                "main",
                vec![(
                    "b.go",
                    b"c := LegacyAuthClient{}\nd := LegacyAuthClient{}\n".to_vec(),
                )],
            )],
        ),
        (
            "h/acme/secret",
            "main",
            vec![("main", vec![("s.go", b"HiddenNeedleX1\n".to_vec())])],
        ),
    ]
}

/// bob's view, with `HELD` held and not served (D37 `repo_held`).
#[derive(Debug)]
struct Held(RefSetVisibility);

impl Visibility for Held {
    fn view(&self, p: &Principal, snap: &dyn IndexSnapshot) -> anyhow::Result<VisibleView> {
        let pending = PendingView {
            held_repos: BTreeMap::from([(
                HELD.to_string(),
                RepoHeld {
                    why: HeldWhy::Cap,
                    served: false,
                    checked_at: Some(ManualClock::fixed().now()),
                },
            )]),
            ..PendingView::default()
        };
        Ok(self.0.view(p, snap)?.with_pending(snap, pending))
    }
}

struct Stand {
    /// Every repo served, nothing held.
    ok: String,
    /// The same index, with `HELD` held.
    held: String,
}

fn rules() -> serde_json::Value {
    serde_json::json!({"principals": {
        "alice": ["h/acme/*"],
        "bob": ["h/acme/*", "!h/acme/secret"],
    }})
}

fn stand() -> &'static Stand {
    static S: OnceLock<Stand> = OnceLock::new();
    S.get_or_init(|| {
        let dir = tmp();
        let m = make_corpus(&dir.path().join("m"), &spec());
        let snap = build_index(&m, &dir.path().join("idx"));
        let ok = serve(core(&snap, visibility(rules())), HttpConfig::default());
        let held_vis = Held(
            RefSetVisibility::from_json_str(&rules().to_string(), ManualClock::fixed().now())
                .unwrap(),
        );
        let held = serve(core(&snap, Arc::new(held_vis)), HttpConfig::default());
        till_exit(dir);
        Stand { ok, held }
    })
}

fn root() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
}

fn script() -> PathBuf {
    root().join("scripts/lf-ci-check.sh")
}

#[derive(Debug)]
struct Out {
    code: i32,
    out: String,
    err: String,
}

/// `sh <script> ARGS` with a clean environment: the stand's URL, `token`,
/// the built `lfrg`, and no proxy or user config.
fn run_sh(script: &Path, url: &str, token: &str, lfrg: &str, args: &[&str]) -> Out {
    let home = tmp();
    let o = Command::new("sh")
        .arg(script)
        .args(args)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join("config"))
        .env("LANTERNFISH_URL", url)
        .env("LANTERNFISH_TOKEN", token)
        .env("LFRG", lfrg)
        .env("LF_TIMEOUT", "60")
        .current_dir(home.path())
        .output()
        .unwrap();
    Out {
        code: o.status.code().unwrap_or(-1),
        out: String::from_utf8_lossy(&o.stdout).into_owned(),
        err: String::from_utf8_lossy(&o.stderr).into_owned(),
    }
}

fn check(url: &str, token: &str, args: &[&str]) -> Out {
    run_sh(&script(), url, token, env!("CARGO_BIN_EXE_lfrg"), args)
}

fn tools_present() {
    for t in ["sh", "curl", "jq"] {
        let ok = Command::new("sh")
            .args(["-c", &format!("command -v {t}")])
            .output()
            .is_ok_and(|o| o.status.success());
        assert!(ok, "the recipe needs `{t}` on PATH");
    }
}

/// The two forms on one pattern: `lfrg absent PATTERN` and
/// `api absent 'case:yes repo:^h/acme/ PATTERN'`.
fn both_absent(url: &str, token: &str, pat: &str) -> [Out; 2] {
    let q = format!("case:yes repo:^h/acme/ {pat}");
    [
        check(url, token, &["lfrg", "absent", "--all-refs", pat]),
        check(url, token, &["api", "absent", &q]),
    ]
}

#[test]
fn case_1_absent_passes() {
    tools_present();
    for o in both_absent(&stand().ok, BOB, NOWHERE) {
        assert_eq!(o.code, 0, "{o:?}");
        assert!(o.out.contains("ok: 0"), "{o:?}");
    }
}

#[test]
fn case_2_present_fails() {
    tools_present();
    for o in both_absent(&stand().ok, BOB, PRESENT) {
        assert_eq!(o.code, 1, "{o:?}");
        assert!(o.out.contains("h/acme/beta"), "{o:?}");
    }
}

#[test]
fn case_3_held_fails_as_incomplete_never_passes() {
    tools_present();
    for pat in [NOWHERE, PRESENT] {
        for o in both_absent(&stand().held, BOB, pat) {
            assert_eq!(o.code, 2, "{pat}: {o:?}");
            assert!(o.out.contains("INCOMPLETE"), "{pat}: {o:?}");
            assert!(
                format!("{}{}", o.out, o.err).contains(HELD),
                "names the held repo: {o:?}"
            );
        }
    }
}

/// The trap the recipe exists to avoid: a naive check passes on the held
/// stand, where the real one fails. If this ever stops holding, case 3 no
/// longer proves anything.
#[test]
fn naive_recipes_pass_on_the_held_stand() {
    tools_present();
    let naive = root().join("crates/lanternfish-client/tests/data/ci-naive.sh");
    let lfrg = env!("CARGO_BIN_EXE_lfrg");
    let q = format!("case:yes repo:^h/acme/ {NOWHERE}");
    for args in [vec!["lfrg", "--all-refs", NOWHERE], vec!["api", q.as_str()]] {
        let o = run_sh(&naive, &stand().held, BOB, lfrg, &args);
        assert_eq!(o.code, 0, "naive {args:?} passes on held: {o:?}");
    }
    // ... while it still catches a plain hit, so it looks like it works.
    let qp = format!("case:yes repo:^h/acme/ {PRESENT}");
    for args in [vec!["lfrg", PRESENT], vec!["api", qp.as_str()]] {
        let o = run_sh(&naive, &stand().ok, BOB, lfrg, &args);
        assert_eq!(o.code, 1, "naive {args:?} catches a hit: {o:?}");
    }
}

/// Hidden equals absent: the CI token's visibility is the check's scope.
#[test]
fn hidden_is_absent_for_the_ci_token() {
    tools_present();
    // Positive control: alice sees the repo, so the check reaches it.
    for o in both_absent(&stand().ok, ALICE, HIDDEN) {
        assert_eq!(o.code, 1, "{o:?}");
    }
    let hidden = both_absent(&stand().ok, BOB, HIDDEN);
    let nowhere = both_absent(&stand().ok, BOB, NOWHERE2);
    for (h, n) in hidden.iter().zip(&nowhere) {
        assert_eq!(h.code, 0, "{h:?}");
        assert_eq!(
            (h.code, &h.out, h.err.replace(HIDDEN, NOWHERE2)),
            (n.code, &n.out, n.err.clone())
        );
    }
}

#[test]
fn ratchet_both_forms() {
    tools_present();
    let dir = tmp();
    let file = |name: &str, body: &str| {
        let p = dir.path().join(name);
        std::fs::write(&p, body).unwrap();
        p.to_str().unwrap().to_string()
    };
    let q = format!("case:yes repo:^h/acme/ {PRESENT}");
    let qn = format!("case:yes repo:^h/acme/ {NOWHERE}");
    let st = stand();
    let both = |url: &str, query: &str, pat: &str, f: &str| {
        [
            check(url, BOB, &["lfrg", "ratchet", f, "--all-refs", pat]),
            check(url, BOB, &["api", "ratchet", query, f]),
        ]
    };
    // Equal: pass.
    for o in both(&st.ok, &q, PRESENT, &file("eq", "2\n")) {
        assert_eq!(o.code, 0, "{o:?}");
        assert!(o.out.contains("ok: 2"), "{o:?}");
    }
    // Fell: pass, and say so.
    for o in both(&st.ok, &q, PRESENT, &file("hi", "3")) {
        assert_eq!(o.code, 0, "{o:?}");
        assert!(o.out.contains("count fell: 2 < 3"), "{o:?}");
    }
    // Zero matches against zero: pass.
    for o in both(&st.ok, &qn, NOWHERE, &file("zero", "0\n")) {
        assert_eq!(o.code, 0, "{o:?}");
    }
    // Rose: fail.
    for o in both(&st.ok, &q, PRESENT, &file("lo", "1\n")) {
        assert_eq!(o.code, 1, "{o:?}");
        assert!(o.out.contains("count rose: 2 > 1"), "{o:?}");
    }
    // Held: incomplete, even though the visible count did not rise.
    for o in both(&st.held, &q, PRESENT, &file("eq2", "2\n")) {
        assert_eq!(o.code, 2, "{o:?}");
    }
    for o in both(&st.held, &qn, NOWHERE, &file("zero2", "0\n")) {
        assert_eq!(o.code, 2, "{o:?}");
    }
    // A bad or missing ratchet file: other failure.
    for body in [
        "",
        "two\n",
        "-1\n",
        "2 3\n",
        "1.5\n",
        // Past the shell's integer range: a numeric test would error.
        "99999999999999999999\n",
        "1000000000000000000\n",
    ] {
        for o in both(&st.ok, &q, PRESENT, &file("bad", body)) {
            assert_eq!(o.code, 3, "{body:?}: {o:?}");
        }
    }
    let missing = dir.path().join("missing").to_str().unwrap().to_string();
    for o in both(&st.ok, &q, PRESENT, &missing) {
        assert_eq!(o.code, 3, "{o:?}");
    }
}

/// A one-shot stub server: answers every request with `200` and `body`.
fn stub(body: &'static str) -> String {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for c in l.incoming() {
            let Ok(mut c) = c else { break };
            let mut buf = [0u8; 8192];
            let _ = c.read(&mut buf);
            let _ = write!(
                c,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    url
}

/// A 200 whose `Lanternfish` is not literally `complete: true` is not a pass
/// (fail closed): false, a missing key, null and a non-boolean all exit 3. jq's `//` treats
/// `false` as absent, so a naive `.complete // true` passes the first.
#[test]
fn api_200_must_say_complete_true() {
    tools_present();
    let ok = r#"{"Result":{"Files":[],"MatchCount":0},"Lanternfish":{"complete":true}}"#;
    let o = check(&stub(ok), BOB, &["api", "absent", "q"]);
    assert_eq!(o.code, 0, "positive control: {o:?}");
    // Error mode's real 200 has no `Lanternfish` at all: complete by contract.
    let bare = r#"{"Result":{"Files":[],"MatchCount":0}}"#;
    assert_eq!(check(&stub(bare), BOB, &["api", "absent", "q"]).code, 0);
    for body in [
        r#"{"Result":{"Files":[],"MatchCount":0},"Lanternfish":{"complete":false}}"#,
        r#"{"Result":{"Files":[],"MatchCount":0},"Lanternfish":{}}"#,
        r#"{"Result":{"Files":[],"MatchCount":0},"Lanternfish":{"complete":null}}"#,
        r#"{"Result":{"Files":[],"MatchCount":0},"Lanternfish":{"complete":"true"}}"#,
        r#"{"Result":{"Files":[],"MatchCount":0},"Lanternfish":{"complete":1}}"#,
        r#"{"Result":{"Files":[],"MatchCount":0},"Lanternfish":"x"}"#,
    ] {
        let o = check(&stub(body), BOB, &["api", "absent", "q"]);
        assert_eq!(o.code, 3, "{body}: {o:?}");
    }
}

/// Anything but a well-formed, complete answer fails, and not as a pass.
#[test]
fn fails_closed() {
    tools_present();
    let st = stand();
    // A token the server does not know (401).
    for o in both_absent(&st.ok, "tok-nobody-0123456789", NOWHERE) {
        assert_eq!(o.code, 3, "{o:?}");
    }
    // No server listening.
    let dead = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    };
    for o in both_absent(&dead, BOB, NOWHERE) {
        assert_eq!(o.code, 3, "{o:?}");
    }
    // No lfrg binary.
    let o = run_sh(
        &script(),
        &st.ok,
        BOB,
        "/nonexistent/lfrg",
        &["lfrg", "absent", NOWHERE],
    );
    assert_eq!(o.code, 3, "{o:?}");
    // A query the server refuses (400): `context:` on /api/search (D73).
    let o = check(&st.ok, BOB, &["api", "absent", "context:global foo"]);
    assert_eq!(o.code, 3, "{o:?}");
    // lfrg refuses a bad flag combination (its exit 2).
    let o = check(&st.ok, BOB, &["lfrg", "absent", "-l", "-c", NOWHERE]);
    assert_eq!(o.code, 3, "{o:?}");
    // Usage.
    for args in [
        vec![],
        vec!["lfrg"],
        vec!["api", "absent"],
        vec!["api", "ratchet", "q"],
        vec!["api", "absent", "q", "extra"],
        vec!["grep", "absent", "q"],
    ] {
        let o = check(&st.ok, BOB, &args);
        assert_eq!(o.code, 3, "{args:?}: {o:?}");
    }
}

/// The guide's example command lines are well-formed: run against the
/// stand, each is a pass or a fail on content (0 or 1), never a usage,
/// flag or query error (3). Its ratchet files hold 0.
#[test]
fn guide_examples_run() {
    tools_present();
    let guide = std::fs::read_to_string(root().join("docs/operator-guide.md")).unwrap();
    let dir = tmp();
    std::fs::create_dir_all(dir.path().join("ci")).unwrap();
    std::fs::write(dir.path().join("ci/deprecated.count"), "0\n").unwrap();
    let mut n = 0;
    for line in guide
        .lines()
        .filter(|l| l.starts_with("scripts/lf-ci-check.sh "))
    {
        let cmd = line.replacen(
            "scripts/lf-ci-check.sh",
            &format!("sh '{}'", script().display()),
            1,
        );
        let o = Command::new("sh")
            .args(["-c", &cmd])
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", dir.path())
            .env("XDG_CONFIG_HOME", dir.path().join("config"))
            .env("LANTERNFISH_URL", &stand().ok)
            .env("LANTERNFISH_TOKEN", BOB)
            .env("LFRG", env!("CARGO_BIN_EXE_lfrg"))
            .current_dir(dir.path())
            .output()
            .unwrap();
        let code = o.status.code();
        assert!(
            matches!(code, Some(0 | 1)),
            "{line}: {code:?}\n{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        n += 1;
    }
    assert_eq!(n, 4, "the guide's four example lines");
}
