//! The quick start's generator and the daemon binary end to end, without
//! Docker (design `install.md` §8.1 item 8): `quickstart scan` over the
//! `make_fixtures.sh` repos plus a working copy and a repository with no
//! commits, piped into `quickstart init`, with `--git-port` pointed at the
//! localhost `git daemon` of `tests/common`. The daemon runs the generated
//! config with `[serve] listen` moved to `127.0.0.1:<port>` (rule 3 accepts
//! loopback, so `public_url` and the listener agree). The solo quick start
//! serves TLS with its own certificate: every request here goes over TLS
//! to exactly that certificate (the pin `init` prints), and plain HTTP to
//! the listener gets no answer. Then: UI sign-in with CSRF, search, file
//! view, a wrong token (401), a bad `Host` (400, 403), a stop and a restart
//! that reuses the token and the stored generation, and neither token in
//! any log. Localhost only; fixture-verified only.

mod common;

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Daemon, GitDaemon, eventually, spawn};
use serde_json::{Value, json};

struct Stand {
    dir: tempfile::TempDir,
    _git: GitDaemon,
    conf: PathBuf,
    config: PathBuf,
    port: u16,
    init_out: String,
}

fn git(args: &[&str]) {
    let mut c = Command::new(lanternfish_core::git::git_binary());
    lanternfish_core::git::scrub_env(&mut c);
    let out = c
        .args([
            "-c",
            "protocol.file.allow=always",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn qs(args: &[&str], stdin: &[u8]) -> (bool, String, String) {
    let mut c = Command::new(common::bin())
        .arg("quickstart")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(stdin).unwrap();
    let out = c.wait_with_output().unwrap();
    (
        out.status.success(),
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn stand() -> Stand {
    stand_with(|_| {})
}

/// The stand, with `extra` run on the repository tree before the scan.
fn stand_with(extra: impl FnOnce(&Path)) -> Stand {
    use std::os::unix::fs::DirBuilderExt;
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let tree = dir.path().join("tree");
    lanternfish_core::fixtures::build(&tree).unwrap();
    let s = |p: &Path| p.to_str().unwrap().to_string();
    git(&[
        "clone",
        "-q",
        &s(&tree.join("alpha.git")),
        &s(&tree.join("wc")),
    ]);
    git(&["init", "-q", &s(&tree.join("empty"))]);
    extra(&tree);
    let g = GitDaemon::start(&tree);

    let (ok, scan, err) = qs(&["scan", "--root", &s(&tree)], b"");
    assert!(ok, "{err}");
    let conf = dir.path().join("conf");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&conf)
        .unwrap();
    let port = free_port();
    let (ok, init_out, err) = qs(
        &[
            "init",
            "--conf",
            &s(&conf),
            "--port",
            &port.to_string(),
            "--repos-from",
            "-",
            "--git-port",
            &g.port.to_string(),
            "--disk-floor-gb",
            "0",
            "--conf-mount",
            &s(&conf),
            "--data-dir",
            &s(&dir.path().join("data")),
            "--tls-clients",
        ],
        scan.as_bytes(),
    );
    assert!(ok, "{err}");
    let config = conf.join(lanternfish_daemon::quickstart::CONFIG_FILE);
    let t = std::fs::read_to_string(&config).unwrap();
    let t = t
        .replace(
            "listen = \"0.0.0.0:18765\"",
            &format!("listen = \"127.0.0.1:{port}\""),
        )
        .replace("listen = \"127.0.0.1:18766\"", "listen = \"127.0.0.1:0\"");
    std::fs::write(&config, &t).unwrap();
    // Every request of these tests goes to exactly the certificate init
    // made (the daemon's own pinned client, as `healthcheck` uses).
    let tls = lanternfish_daemon::config::Config::parse(&t)
        .unwrap()
        .serve
        .tls
        .expect("the solo quick start serves TLS");
    *CLIENT.lock().unwrap() = Some(lanternfish_daemon::tls::pinned_client_config(&tls).unwrap());
    Stand {
        dir,
        _git: g,
        conf,
        config,
        port,
        init_out,
    }
}

impl Stand {
    fn token(&self) -> String {
        let (ok, out, err) = qs(&["token", "--conf", self.conf.to_str().unwrap()], b"");
        assert!(ok, "{err}");
        out.trim_end().to_string()
    }
    fn secret(&self, name: &str) -> String {
        std::fs::read_to_string(self.conf.join("secrets").join(name)).unwrap()
    }
    fn authority(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }
}

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Resp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    fn cookie(&self, prefix: &str) -> Option<String> {
        self.headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
            .map(|(_, v)| v.split(';').next().unwrap().to_string())
            .find(|c| c.starts_with(prefix) && !c.ends_with('='))
    }
}

/// The pinned TLS client of the current stand.
static CLIENT: Mutex<Option<Arc<rustls::ClientConfig>>> = Mutex::new(None);

/// One exchange over TLS with the stand's certificate: what came back.
fn exchange(addr: &str, req: &[u8]) -> Vec<u8> {
    let cfg = CLIENT.lock().unwrap().clone().expect("a stand");
    let tcp = TcpStream::connect(addr).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let name = rustls::pki_types::ServerName::try_from("127.0.0.1").unwrap();
    let conn = rustls::ClientConnection::new(cfg, name).unwrap();
    let mut s = rustls::StreamOwned::new(conn, tcp);
    s.write_all(req).unwrap();
    s.flush().unwrap();
    let mut out = Vec::new();
    match s.read_to_end(&mut out) {
        Ok(_) => {}
        // A peer that closes without close_notify after a full response.
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof && !out.is_empty() => {}
        Err(e) => panic!("TLS read from {addr}: {e}"),
    }
    out
}

/// One HTTP/1.1 request over TLS with an explicit `Host`.
fn raw(addr: &str, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Resp {
    let mut req = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    let out = exchange(addr, req.as_bytes());
    let end = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8(out[..end].to_vec()).unwrap();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    let mut body = out[end + 4..].to_vec();
    if headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("transfer-encoding") && v == "chunked")
    {
        let (mut b, mut d) = (&body[..], Vec::new());
        loop {
            let nl = b.windows(2).position(|w| w == b"\r\n").unwrap();
            let n =
                usize::from_str_radix(std::str::from_utf8(&b[..nl]).unwrap().trim(), 16).unwrap();
            b = &b[nl + 2..];
            if n == 0 {
                break;
            }
            d.extend_from_slice(&b[..n]);
            b = &b[n + 2..];
        }
        body = d;
    }
    Resp {
        status,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    }
}

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// One API tool call over TLS (`Host` the listener's address).
fn tool(addr: &str, token: &str, name: &str, args: Value) -> (u16, Value) {
    let auth = format!("Bearer {token}");
    let r = raw(
        addr,
        "POST",
        &format!("/v1/tools/{name}"),
        &[
            ("Host", addr),
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        &args.to_string(),
    );
    (
        r.status,
        serde_json::from_str(&r.body).unwrap_or(Value::Null),
    )
}

/// Sign in through the UI's form (CSRF, exact `Origin`): the session
/// cookie.
fn sign_in(s: &Stand, addr: &str, token: &str) -> Result<String, u16> {
    let host = s.authority();
    let r = raw(addr, "GET", "/login", &[("Host", &host)], "");
    assert_eq!(r.status, 200, "{}", r.body);
    let login = r.cookie("__Host-lf_login").expect("login cookie");
    let i = r.body.find("name=\"csrf\" value=\"").expect("csrf field") + 19;
    let csrf = r.body[i..i + r.body[i..].find('"').unwrap()].to_string();
    let origin = format!("https://{host}");
    let r = raw(
        addr,
        "POST",
        "/login",
        &[
            ("Host", &host),
            ("Origin", &origin),
            ("Sec-Fetch-Site", "same-origin"),
            ("Content-Type", "application/x-www-form-urlencoded"),
            ("Cookie", &login),
        ],
        &format!("csrf={}&token={}", enc(&csrf), enc(token)),
    );
    if r.status != 303 {
        return Err(r.status);
    }
    Ok(r.cookie("__Host-lf_session").expect("session cookie"))
}

/// Repos with a hit for `q` on any ref.
fn repos_hit(addr: &str, token: &str, q: &str) -> (BTreeSet<String>, Value) {
    let (st, v) = tool(
        addr,
        token,
        "search_code",
        json!({"query": q, "mode": "files", "refs": ["refs/**"], "k": null}),
    );
    assert_eq!(st, 200, "{v}");
    let repos = v["results"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["repo"].as_str().map(str::to_string))
        .collect();
    (repos, v)
}

fn listening_generation(d: &Daemon) -> (usize, u64) {
    let ev = d.events.lock().unwrap();
    let i = ev
        .iter()
        .position(|v| v["event"] == "listening" && v["listener"] == "query")
        .unwrap();
    (i, ev[i]["generation"].as_u64().unwrap())
}

/// One plain-HTTP request to `addr` with the token: whatever came back.
fn plain_http(addr: &str, path: &str, token: &str) -> Vec<u8> {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\
         Authorization: Bearer {token}\r\nContent-Type: application/json\r\n\
         Content-Length: 2\r\n\r\n{{}}"
    );
    let _ = s.write_all(req.as_bytes());
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    out
}

fn sigterm(d: &mut Daemon) {
    common::send_sigterm(&d.child);
    let st = eventually(Duration::from_secs(45), "exit after SIGTERM", || {
        d.child.try_wait().unwrap()
    });
    assert!(st.success(), "daemon exit after SIGTERM: {st}");
}

/// Every file under `dir` with its bytes and mode (directories too).
fn tree_of(dir: &Path) -> Vec<(PathBuf, u32, Vec<u8>)> {
    use std::os::unix::fs::PermissionsExt;
    let mut out = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            let m = std::fs::symlink_metadata(&p).unwrap();
            let rel = p.strip_prefix(dir).unwrap().to_path_buf();
            if m.is_dir() {
                todo.push(p.clone());
                out.push((rel, m.permissions().mode(), Vec::new()));
            } else {
                out.push((rel, m.permissions().mode(), std::fs::read(&p).unwrap()));
            }
        }
    }
    out.sort();
    out
}

/// A solo `init` runs only for a quick start script of the image's own
/// version, which passes `--tls-clients`. The calls of a script without it
/// (these argument lists, with and without a scan report and
/// `--rotate-token`) are refused, on an empty conf and on a kept one,
/// with nothing written; with the flag, the same calls work. Team init
/// takes no such flag (`tests/team.rs`).
#[test]
fn solo_init_needs_the_quick_start_script_of_its_version() {
    use std::os::unix::fs::DirBuilderExt;
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let tree = dir.path().join("tree");
    lanternfish_core::fixtures::build(&tree).unwrap();
    let s = |p: &Path| p.to_str().unwrap().to_string();
    let (ok, scan, err) = qs(&["scan", "--root", &s(&tree)], b"");
    assert!(ok, "{err}");
    let want = "this image's quickstart init needs the quick start script (quickstart.sh) \
                of the same version as the image: use that script; nothing was written";
    let calls: [(&[&str], &[u8]); 3] = [
        (&["--repos-from", "-"], scan.as_bytes()),
        (&["--url", "https://example.com/a/b.git"], b""),
        (
            &["--url", "https://example.com/a/b.git", "--rotate-token"],
            b"",
        ),
    ];
    for (i, (extra, stdin)) in calls.iter().enumerate() {
        let conf = dir.path().join(format!("conf{i}"));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&conf)
            .unwrap();
        let mut args = vec![
            "init",
            "--conf",
            conf.to_str().unwrap(),
            "--port",
            "8765",
            "--disk-floor-gb",
            "5",
        ];
        args.extend_from_slice(extra);
        // An empty conf: refused, nothing written.
        let (ok, out, err) = qs(&args, stdin);
        assert!(!ok, "call {i} {args:?} was accepted: {out}");
        assert!(err.contains(want), "call {i}: {err}");
        assert!(out.is_empty(), "call {i}: {out}");
        assert_eq!(tree_of(&conf), Vec::new(), "call {i} wrote into the conf");
        // With the flag the same call works.
        let mut with = args.clone();
        with.push("--tls-clients");
        let (ok, out, err) = qs(&with, stdin);
        assert!(ok, "call {i} with --tls-clients: {err}");
        assert!(out.contains("certificate: new sha256/"), "call {i}: {out}");
        // A kept conf: refused, every file as it was.
        let before = tree_of(&conf);
        assert!(!before.is_empty());
        let (ok, out, err) = qs(&args, stdin);
        assert!(!ok, "call {i} {args:?} on a kept conf was accepted: {out}");
        assert!(err.contains(want), "call {i}: {err}");
        assert_eq!(tree_of(&conf), before, "call {i} changed the kept conf");
    }
}

/// The stand's config in the plaintext form a quick start of 0.1.0 wrote
/// for a solo project (its header and `published_loopback`), with the
/// first line `first`.
fn plaintext_form(tls_text: &str, port: u16, first: &str) -> String {
    let (a, b) = (
        tls_text.find("data_dir = ").unwrap(),
        tls_text.find("[serve]\n").unwrap(),
    );
    let c = tls_text.find("[serve.ui]\n").unwrap();
    format!(
        "{first}\n\
         # mode: one static token, plaintext on the host's loopback only, every\n\
         # repository granted to one principal. Not a deployment: see the operator\n\
         # guide §1.5.\n\
         {}[serve]\nlisten = \"127.0.0.1:{port}\"\ntransport = \"published_loopback\"\n\
         published_loopback_note = \"lanternfish quick start: compose publishes 127.0.0.1:{port} \
         only\"\nallow_dev_tokens_on_network = true\n\n{}",
        &tls_text[a..b],
        &tls_text[c..],
    )
    .replace(
        &format!("public_url = \"https://127.0.0.1:{port}\""),
        &format!("public_url = \"http://127.0.0.1:{port}\""),
    )
}

/// `check-config` on `config`: (success, stderr).
fn check_config(config: &Path) -> (bool, String) {
    let out = Command::new(common::bin())
        .args(["check-config", "--config"])
        .arg(config)
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The config a quick start of 0.1.0 wrote for a solo project (its first
/// line, `published_loopback`) is refused by `check-config` and by `run`,
/// before any listener opens, with the text that names the quick start
/// script of the image's version. The same config without that first
/// line (written by hand, or the header edited) and this version's
/// config are accepted.
#[test]
fn a_solo_config_from_an_earlier_quick_start_is_refused() {
    let _serial = common::serial();
    let s = stand();
    let tls_text = std::fs::read_to_string(&s.config).unwrap();
    let want = "this config was generated by the quick start of an earlier version: run `up` \
                with the quick start script (quickstart.sh) of this image's version";
    let old = plaintext_form(
        &tls_text,
        s.port,
        "# Generated by `lanternfish-daemon quickstart init`. Single-user evaluation",
    );
    std::fs::write(&s.config, &old).unwrap();
    let (ok, err) = check_config(&s.config);
    assert!(!ok, "check-config accepted it: {err}");
    assert!(err.contains(want), "{err}");
    // run: refused at once; nothing listens on the port.
    let mut child = Command::new(common::bin())
        .args(["run", "--config"])
        .arg(&s.config)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break Some(st);
        }
        if std::time::Instant::now() > deadline {
            break None;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let served = TcpStream::connect(("127.0.0.1", s.port)).is_ok();
    if status.is_none() {
        let _ = child.kill();
    }
    let out = child.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        status.is_some_and(|st| !st.success()),
        "run kept running or succeeded (port served: {served}): {err}"
    );
    assert!(!served, "something listened on the port");
    assert!(err.contains(want), "{err}");
    assert!(!err.contains("\"listening\""), "{err}");
    // Accepted: the same config with another first line (hand-written, or
    // the header edited), with none, and this version's config.
    for first in [
        "# my evaluation config",
        "",
        "# Generated by `lanternfish-daemon quickstart init`.",
    ] {
        std::fs::write(&s.config, plaintext_form(&tls_text, s.port, first)).unwrap();
        let (ok, err) = check_config(&s.config);
        assert!(ok, "first line {first:?}: {err}");
    }
    std::fs::write(&s.config, &tls_text).unwrap();
    let (ok, err) = check_config(&s.config);
    assert!(ok, "{err}");
}

/// R125: a volume with less free space than `disk_floor_gb` is refused by
/// `check-config`, and a daemon started anyway says why on `/readyz`: the
/// index role fails with reason `disk_floor` and the query listener's
/// `not_ready` is `disk_floor`, not a bare `waiting`.
#[test]
fn a_disk_floor_the_volume_cannot_meet_is_refused_and_named_on_readyz() {
    let _serial = common::serial();
    let s = stand();
    let t = std::fs::read_to_string(&s.config).unwrap();
    assert!(t.contains("disk_floor_gb = 0"), "{t}");
    // 100 million GiB: more than any volume.
    std::fs::write(
        &s.config,
        t.replace("disk_floor_gb = 0", "disk_floor_gb = 100000000"),
    )
    .unwrap();
    // A missing index directory is not measured (the config may be for
    // another machine): check-config only warns.
    let out = Command::new(common::bin())
        .args(["check-config", "--config"])
        .arg(&s.config)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(err.contains("disk floor not checked:"), "{err}");
    // Once it exists it is measured, and refused.
    let data = s.dir.path().join("data");
    std::fs::create_dir_all(data.join("index")).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let out = Command::new(common::bin())
        .args(["check-config", "--config"])
        .arg(&s.config)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(
        err.contains("GiB free, below index.disk_floor_gb = 100000000")
            && err.contains("disk_floor"),
        "{err}"
    );
    let d = spawn(&s.config, &[]);
    let ops = eventually(Duration::from_secs(60), "ops listener", || {
        let o = d.ops.lock().unwrap().clone();
        (!o.is_empty()).then_some(o)
    });
    let ops_token = s.secret("ops.token");
    let v = eventually(Duration::from_secs(180), "readyz names disk_floor", || {
        let (_, b) = common::request(&ops, "GET", "/readyz", Some(ops_token.trim()), b"");
        let v: Value = serde_json::from_slice(&b).ok()?;
        (v["index"]["index_failing_reason"] == "disk_floor").then_some(v)
    });
    assert_eq!(v["ready"], false, "{v}");
    assert_eq!(v["serve"]["not_ready"], "disk_floor", "{v}");
    assert!(v["index"]["index_failing_s"].is_u64(), "{v}");
}

#[test]
fn quick_start_end_to_end() {
    let _serial = common::serial();
    let s = stand();
    // init's own output: the configured count and the certificate's pin,
    // no token.
    let pin = lanternfish_daemon::selfcert::leaf_pin(&s.conf.join("secrets/tls.crt")).unwrap();
    assert!(
        s.init_out.ends_with(&format!(
            "configured: 6 repositories (6 local, 0 by URL); skipped: 0; not searched: 0; \
             sign-in token: new; \
             certificate: new {pin}\n"
        )),
        "{}",
        s.init_out
    );
    let (token, ops) = (s.token(), s.secret("ops.token"));
    assert_eq!(token.len(), 43);
    assert!(!s.init_out.contains(&token) && !s.init_out.contains(&ops));
    let cfg = std::fs::read_to_string(&s.config).unwrap();
    assert!(!cfg.contains(&token) && !cfg.contains(&ops));

    // ---- first start
    let mut d = spawn(&s.config, &[]);
    // The repository with no commits does not hold back `listening`.
    let q = d.wait_query(Duration::from_secs(180));
    assert_eq!(q, s.authority());
    let (_, gen1) = listening_generation(&d);
    // The query listener serves TLS only: plain HTTP, with the right token
    // or a wrong one, gets no HTTP answer: one fatal TLS alert
    // (decode_error) and the connection closed, the same bytes either way.
    for path in ["/v1/tools/list_refs", "/mcp", "/login"] {
        let r = plain_http(&q, path, &token);
        assert_eq!(
            r,
            [0x15, 0x03, 0x03, 0x00, 0x02, 0x02, 0x32],
            "{path}: {r:02x?}"
        );
        assert_eq!(r, plain_http(&q, path, "wrong-token-0123456789"), "{path}");
    }
    {
        let ev = d.events.lock().unwrap();
        let bound = ev
            .iter()
            .find(|v| v["event"] == "bound" && v["listener"] == "query")
            .unwrap();
        assert_eq!(bound["transport"], "tls", "{bound}");
    }

    // Every fixture repository with commits answers (the working copy
    // holds alpha's history).
    eventually(Duration::from_secs(120), "every repo answers", || {
        let (a, _) = repos_hit(&q, &token, "HttpClient");
        let (e, _) = repos_hit(&q, &token, "CRLF_MARKER");
        let want: BTreeSet<String> = [
            "local/alpha",
            "local/alpha-fork",
            "local/vendorer",
            "local/wc",
        ]
        .map(String::from)
        .into();
        (a == want && e == BTreeSet::from(["local/edge".to_string()])).then_some(())
    });

    // UI: sign in, search, open a file.
    let session = sign_in(&s, &q, &token).unwrap();
    let host = s.authority();
    let r = raw(
        &q,
        "GET",
        "/search?q=HttpClient&refs=refs%2F**",
        &[("Host", &host), ("Cookie", &session)],
        "",
    );
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.body.contains("local/alpha") && r.body.contains("http_client.go"));
    let r = raw(
        &q,
        "GET",
        "/file?repo=local%2Fwc&path=src%2Fhttp_client.go",
        &[("Host", &host), ("Cookie", &session)],
        "",
    );
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.body.contains("<tr id=\"L1\">"), "{}", r.body);

    // A wrong token is 401, on the API and on the sign-in form.
    let (st, _) = tool(
        &q,
        "wrong-token-0123456789",
        "search_code",
        json!({"query": "x"}),
    );
    assert_eq!(st, 401);
    assert_eq!(sign_in(&s, &q, "wrong-token-0123456789").unwrap_err(), 200);
    // The ops token is not a query token.
    let (st, _) = tool(&q, ops.trim(), "search_code", json!({"query": "x"}));
    assert_eq!(st, 401);
    // A Host other than public_url's authority is 400 on a UI route,
    // except a page GET on `localhost` at the same port, which is
    // redirected to public_url (R159).
    let local = format!("localhost:{}", s.port);
    let r = raw(&q, "POST", "/login", &[("Host", &local)], "");
    assert_eq!(r.status, 400, "{}", r.body);
    let r = raw(&q, "GET", "/login?x=1", &[("Host", &local)], "");
    assert_eq!(r.status, 302, "{}", r.body);
    assert_eq!(
        r.header("location"),
        Some(format!("https://{}/login?x=1", s.authority()).as_str())
    );
    // A name that is not a loopback name is refused before the token is
    // read, on the API, /mcp and the UI alike (R128).
    let auth = format!("Bearer {token}");
    for (m, path) in [
        ("POST", "/v1/tools/list_refs"),
        ("POST", "/mcp"),
        ("GET", "/login"),
    ] {
        let r = raw(
            &q,
            m,
            path,
            &[("Host", "search.example.test"), ("Authorization", &auth)],
            "{}",
        );
        assert_eq!(r.status, 403, "{path}: {}", r.body);
        assert!(r.body.contains("forbidden_host"), "{path}: {}", r.body);
    }

    // ---- stop and start again
    sigterm(&mut d);
    let log1 = d.log.lock().unwrap().clone();
    drop(d);
    let mut d = spawn(&s.config, &[]);
    let q2 = d.wait_query(Duration::from_secs(120));
    assert_eq!(q2, q);
    let (i, gen2) = listening_generation(&d);
    assert!(gen2 >= gen1, "{gen2} < {gen1}");
    // The first answer comes from the stored generation: nothing was built
    // and no fetch changed a tip before `listening`.
    {
        let ev = d.events.lock().unwrap();
        assert!(
            !ev[..i].iter().any(|v| v["event"] == "generation_published"
                || (v["event"] == "tick" && v["changes"].as_u64() != Some(0))),
            "{:?}",
            &ev[..i]
        );
    }
    assert_eq!(s.token(), token, "the token survives a restart");
    sign_in(&s, &q2, &token).unwrap();
    let (a, _) = repos_hit(&q2, &token, "HttpClient");
    assert!(a.contains("local/wc") && a.contains("local/alpha"), "{a:?}");
    sigterm(&mut d);
    let log2 = d.log.lock().unwrap().clone();

    // Neither token in any log.
    for log in [&log1, &log2] {
        assert!(!log.contains(&token), "sign-in token in the log");
        assert!(!log.contains(ops.trim()), "ops token in the log");
        assert!(!log.contains("published_loopback"));
    }
    let _ = &s.dir;
}

/// A quick start set up before its solo mode served TLS keeps its index:
/// the same `data_dir`, indexed under the plaintext `published_loopback`
/// config, is served as is once the config is the TLS one `init` writes
/// (the first answer comes from the stored generation; nothing is built
/// before `listening`).
#[test]
fn a_plaintext_quick_start_keeps_its_index_under_tls() {
    let _serial = common::serial();
    let s = stand();
    let tls_text = std::fs::read_to_string(&s.config).unwrap();
    let token = s.token();
    // The same config in the plaintext form an older init wrote.
    let (a, b) = (
        tls_text.find("[serve]\n").unwrap(),
        tls_text.find("[serve.ui]\n").unwrap(),
    );
    let plain = format!(
        "{}[serve]\nlisten = \"127.0.0.1:{port}\"\ntransport = \"published_loopback\"\n\
         published_loopback_note = \"lanternfish quick start: compose publishes 127.0.0.1:{port} \
         only\"\nallow_dev_tokens_on_network = true\n\n{}",
        &tls_text[..a],
        &tls_text[b..],
        port = s.port
    )
    .replace(
        &format!("public_url = \"https://127.0.0.1:{}\"", s.port),
        &format!("public_url = \"http://127.0.0.1:{}\"", s.port),
    );
    std::fs::write(&s.config, &plain).unwrap();
    let mut d = spawn(&s.config, &[]);
    let q = d.wait_query(Duration::from_secs(180));
    eventually(Duration::from_secs(120), "indexed over plaintext", || {
        let (st, v) = common::tool(
            &q,
            &token,
            "search_code",
            json!({"query": "HttpClient", "mode": "files", "refs": ["refs/**"], "k": null}),
        );
        (st == 200 && v["results"].as_array().is_some_and(|r| !r.is_empty())).then_some(())
    });
    let (_, gen1) = listening_generation(&d);
    sigterm(&mut d);
    drop(d);

    // The TLS config, the same data_dir.
    std::fs::write(&s.config, &tls_text).unwrap();
    let mut d = spawn(&s.config, &[]);
    let q2 = d.wait_query(Duration::from_secs(120));
    let (i, gen2) = listening_generation(&d);
    assert!(gen2 >= gen1, "{gen2} < {gen1}");
    {
        let ev = d.events.lock().unwrap();
        assert!(
            !ev[..i].iter().any(|v| v["event"] == "generation_published"
                || (v["event"] == "tick" && v["changes"].as_u64() != Some(0))),
            "{:?}",
            &ev[..i]
        );
    }
    let (hit, _) = repos_hit(&q2, &token, "HttpClient");
    assert!(hit.contains("local/alpha"), "{hit:?}");
    sigterm(&mut d);
}

/// The repository with no commits must be disclosed, not silently absent
/// (design §3.7 item 4, review amendment A13): a search's envelope names
/// it, or `list_refs` answers for it. Today the daemon does neither (an
/// empty repo has no refs, so it is in no view and answers `unknown_repo`
/// exactly like a repo that does not exist): recorded as a blocker in
/// `install.md` "As built"; the assertion stays as specified.
#[test]
#[ignore = "blocker (install.md As built B1): a repository with no commits is not disclosed"]
fn a_repository_with_no_commits_is_disclosed() {
    let _serial = common::serial();
    let s = stand();
    let token = s.token();
    let mut d = spawn(&s.config, &[]);
    let q = d.wait_query(Duration::from_secs(180));
    let (_, v) = repos_hit(&q, &token, "HttpClient");
    let named = v["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .any(|k| k["scope"]["repo"] == "local/empty");
    let (st, refs) = tool(&q, &token, "list_refs", json!({"repo": "local/empty"}));
    assert!(
        named || st == 200,
        "local/empty is silently absent: search skipped = {}, list_refs = {st} {refs}",
        v["skipped"]
    );
    sigterm(&mut d);
}

/// A repository whose `HEAD` names a branch it does not have, its other
/// branches served, is not silently absent: a search names it in
/// `skipped`, held for having no default branch (R168).
#[test]
fn a_head_naming_a_missing_branch_is_reported() {
    let _serial = common::serial();
    let s = stand_with(|tree| {
        let (from, to) = (tree.join("alpha.git"), tree.join("headless"));
        git(&["clone", "-q", from.to_str().unwrap(), to.to_str().unwrap()]);
        git(&[
            "-C",
            to.to_str().unwrap(),
            "symbolic-ref",
            "HEAD",
            "refs/heads/no-such-branch",
        ]);
    });
    let token = s.token();
    let mut d = spawn(&s.config, &[]);
    let q = d.wait_query(Duration::from_secs(180));
    let mut last = Value::Null;
    let held = eventually(Duration::from_secs(120), "local/headless is named", || {
        let (_, v) = repos_hit(&q, &token, "HttpClient");
        let e = v["skipped"]
            .as_array()?
            .iter()
            .find(|k| k["scope"]["repo"] == "local/headless")
            .cloned();
        last = v;
        e
    });
    assert_eq!(held["reason"], "repo_held", "{held} in {last}");
    assert!(
        held["suggested"]["hint"]
            .as_str()
            .is_some_and(|t| t.contains("reports no default branch")),
        "{held}"
    );
    assert_eq!(last["complete"], false, "{last}");
    sigterm(&mut d);
}

/// A commit made after `listening` in a quiet repository is fetched and
/// indexed within the scheduler's ceiling (`[sync] max_interval_s`; design
/// §3.8, as-built slice 2 item 14). The quick start's ceiling is 300 s; it
/// is lowered to 12 s here so the mechanism runs in test time.
#[test]
fn a_new_commit_is_searchable_within_the_poll_ceiling() {
    let _serial = common::serial();
    let s = stand();
    let t = std::fs::read_to_string(&s.config).unwrap();
    assert!(t.contains("max_interval_s = 300\n"));
    std::fs::write(
        &s.config,
        t.replace("max_interval_s = 300\n", "max_interval_s = 12\n"),
    )
    .unwrap();
    let token = s.token();
    let mut d = spawn(&s.config, &[]);
    let q = d.wait_query(Duration::from_secs(180));
    eventually(Duration::from_secs(120), "the working copy answers", || {
        repos_hit(&q, &token, "HttpClient")
            .0
            .contains("local/wc")
            .then_some(())
    });
    let wc = s.dir.path().join("tree").join("wc");
    std::fs::write(
        wc.join("quiet_marker.go"),
        "package wc\n\nfunc QuietRepoMarker() {}\n",
    )
    .unwrap();
    let w = wc.to_str().unwrap();
    git(&["-C", w, "add", "quiet_marker.go"]);
    git(&[
        "-C",
        w,
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.test",
        "commit",
        "-qm",
        "a commit after listening",
    ]);
    let start = std::time::Instant::now();
    eventually(
        Duration::from_secs(60),
        "the new commit is searchable",
        || {
            (repos_hit(&q, &token, "QuietRepoMarker").0 == BTreeSet::from(["local/wc".to_string()]))
                .then_some(())
        },
    );
    // Within the ceiling (+10% jitter) plus an index run.
    assert!(
        start.elapsed() < Duration::from_secs(40),
        "{:?}",
        start.elapsed()
    );
    eprintln!("new commit searchable after {:?}", start.elapsed());
    sigterm(&mut d);
}

/// What `quickstart.sh up` reads from the daemon's log (`wait_listening`;
/// install status, "every repository failing"): on a first start, every
/// repository's failed first fetch is logged as `reconcile_failed` with its
/// `repo` (the configured URL) and `error`, and so is the generation
/// published from what was fetched (`refs`), all **before** the query
/// listener's `listening`. With every fetch failing, that generation has
/// `refs: 0` and the search names none of them: the script's log reading is
/// the only disclosure (B1's class of gap).
#[test]
fn the_first_round_logs_what_the_script_reads() {
    let _serial = common::serial();
    let before_listening = |d: &mut Daemon| {
        d.wait_query(Duration::from_secs(120));
        let (i, _) = listening_generation(d);
        d.events.lock().unwrap()[..i].to_vec()
    };
    let failed = |ev: &[Value]| -> BTreeSet<String> {
        ev.iter()
            .filter(|v| v["event"] == "reconcile_failed")
            .inspect(|v| assert!(!v["error"].as_str().unwrap().is_empty(), "{v}"))
            .map(|v| v["repo"].as_str().unwrap().to_string())
            .collect()
    };
    let refs = |ev: &[Value]| {
        ev.iter()
            .rev()
            .find(|v| v["event"] == "generation_published")
            .map(|v| v["refs"].as_u64().unwrap())
    };

    // One repository unreachable (a mistyped path): the others are indexed.
    let s = stand();
    let t = std::fs::read_to_string(&s.config).unwrap();
    let bad = format!("git://127.0.0.1:{}/nope.git", s._git.port);
    let t = t.replace(
        &format!("git://127.0.0.1:{}/alpha.git\"", s._git.port),
        &format!("{bad}\""),
    );
    std::fs::write(&s.config, t).unwrap();
    let mut d = spawn(&s.config, &[]);
    let ev = before_listening(&mut d);
    assert_eq!(failed(&ev), BTreeSet::from([bad]));
    assert!(refs(&ev).unwrap() > 0, "{ev:?}");
    sigterm(&mut d);

    // Every fetch fails: an empty generation, `listening` at once, and the
    // search is "complete" with nothing skipped.
    let s = stand();
    let dead = free_port();
    let t = std::fs::read_to_string(&s.config).unwrap();
    let n = t.matches("\n[[host.repo]]\n").count();
    std::fs::write(
        &s.config,
        t.replace(
            &format!("127.0.0.1:{}", s._git.port),
            &format!("127.0.0.1:{dead}"),
        ),
    )
    .unwrap();
    let token = s.token();
    let mut d = spawn(&s.config, &[]);
    let ev = before_listening(&mut d);
    assert_eq!(failed(&ev).len(), n, "{ev:?}");
    assert_eq!(refs(&ev), Some(0), "{ev:?}");
    let q = d.query.lock().unwrap().clone();
    let (hit, v) = repos_hit(&q, &token, "HttpClient");
    assert!(hit.is_empty(), "{v}");
    eprintln!(
        "every fetch failed; search says: skipped = {}",
        v["skipped"]
    );
    sigterm(&mut d);
}

/// The stand's config with its `[[host.repo]]` and `[[grant]]` blocks
/// replaced by `repos` (`(path, url)`), as a re-run of `up` with other
/// arguments writes it.
fn with_repos(config: &str, repos: &[(&str, String)]) -> String {
    let head = &config[..config.find("\n[[host.repo]]").unwrap()];
    let p = config.find("\n[[principal]]").unwrap();
    let principal = &config[p..p + config[p..].find("\n[[grant]]").unwrap()];
    let mut t = head.to_string();
    for (path, url) in repos {
        t.push_str(&format!(
            "\n\n[[host.repo]]\npath = \"{path}\"\nurl = \"{url}\""
        ));
    }
    t.push('\n');
    t.push_str(principal);
    for (_, url) in repos {
        t.push_str(&format!(
            "\n[[grant]]\nhost = \"local\"\nrepo = \"{url}\"\nprincipals = [\"evaluator\"]\n"
        ));
    }
    t
}

/// The `startup_indexed` event of a daemon (and the `startup_unserved`
/// URLs logged before it): what `quickstart.sh up` waits for on every
/// start (install review: a restart over an existing index).
fn startup(d: &mut Daemon) -> (Value, BTreeSet<String>, Vec<Value>) {
    let i = d
        .wait_event(0, Duration::from_secs(120), |v| {
            v["event"] == "startup_indexed"
        })
        .unwrap_or_else(|| panic!("no startup_indexed:\n{}", d.log.lock().unwrap()));
    let ev = d.events.lock().unwrap();
    let unserved = ev[..i]
        .iter()
        .filter(|v| v["event"] == "startup_unserved")
        .map(|v| v["url"].as_str().unwrap().to_string())
        .collect();
    let extra = ev[..i]
        .iter()
        .filter(|v| v["event"] == "startup_unconfigured_served")
        .cloned()
        .collect();
    (ev[i].clone(), unserved, extra)
}

/// Install review (restart readiness): `up` over an existing index must
/// learn what **this** start serves, not trust the old generation. Every
/// start logs `startup_indexed` once every host finished its first round
/// since the start and the index ran after it, with `startup_unserved` per
/// configured repository that has no served ref. Sequences: all good;
/// then only a mistyped URL (no destroy); then the good ones plus the typo.
#[test]
fn every_start_reports_what_it_serves() {
    let _serial = common::serial();
    let s = stand();
    let orig = std::fs::read_to_string(&s.config).unwrap();
    let port = s._git.port;
    let url = |p: &str| format!("git://127.0.0.1:{port}/{p}");
    let token = s.token();

    // 1. First start: six configured, only the repository with no commits
    //    unserved (B1, now at least logged).
    let mut d = spawn(&s.config, &[]);
    let (e, unserved, extra) = startup(&mut d);
    assert_eq!(e["configured"], 6, "{e}");
    assert_eq!(unserved, BTreeSet::from([url("empty/.git")]), "{e}");
    assert!(extra.is_empty() && e["unconfigured_served"] == 0, "{e}");
    assert!(e["refs"].as_u64().unwrap() > 0, "{e}");
    sigterm(&mut d);

    // 2. Restart with only a typo configured: the old index answers
    //    `listening` at once, but `startup_indexed` says nothing is served
    //    and the old repositories are not served either.
    let typo = url("nope.git");
    std::fs::write(&s.config, with_repos(&orig, &[("nope", typo.clone())])).unwrap();
    let mut d = spawn(&s.config, &[]);
    let (e, unserved, extra) = startup(&mut d);
    assert_eq!(e["configured"], 1, "{e}");
    assert_eq!(e["unserved"], 1, "{e}");
    assert_eq!(unserved, BTreeSet::from([typo.clone()]));
    assert_eq!(e["refs"], 0, "{e}");
    assert!(extra.is_empty(), "{extra:?}");
    let q = d.query.lock().unwrap().clone();
    assert!(repos_hit(&q, &token, "HttpClient").0.is_empty());
    sigterm(&mut d);

    // 3. The good ones again plus the typo: only the typo and the empty
    //    repository are unserved.
    let mut all: Vec<(&str, String)> = vec![
        ("alpha", url("alpha.git")),
        ("alpha-fork", url("alpha-fork.git")),
        ("edge", url("edge.git")),
        ("empty", url("empty/.git")),
        ("vendorer", url("vendorer.git")),
        ("wc", url("wc/.git")),
    ];
    all.push(("nope", typo.clone()));
    std::fs::write(&s.config, with_repos(&orig, &all)).unwrap();
    let mut d = spawn(&s.config, &[]);
    let (e, unserved, _) = startup(&mut d);
    assert_eq!(e["configured"], 7, "{e}");
    assert_eq!(
        unserved,
        BTreeSet::from([typo.clone(), url("empty/.git")]),
        "{e}"
    );
    assert!(e["refs"].as_u64().unwrap() > 0, "{e}");
    sigterm(&mut d);

    // 4. The same config again (nothing changed, so no ref change wakes the
    //    index): the event still comes, with the same answer.
    let mut d = spawn(&s.config, &[]);
    let (e2, unserved2, _) = startup(&mut d);
    assert_eq!(e2["configured"], 7, "{e2}");
    assert_eq!(e2["generation"], e["generation"], "{e2}");
    assert_eq!(unserved2, BTreeSet::from([typo, url("empty/.git")]));
    sigterm(&mut d);
}

/// The `startup_stale` events of a daemon before its `startup_indexed`.
fn stale_of(d: &Daemon) -> Vec<Value> {
    let ev = d.events.lock().unwrap();
    let i = ev
        .iter()
        .position(|v| v["event"] == "startup_indexed")
        .unwrap();
    ev[..i]
        .iter()
        .filter(|v| v["event"] == "startup_stale")
        .cloned()
        .collect()
}

/// Install re-review (MEDIUMs): on a restart, a repository whose last
/// fetch failed is retried in the first round (its saved backoff would put
/// it after the start's report), so a cause fixed in the meantime is seen
/// and the reason given is this start's; and a repository served from the
/// previous index while its fetch fails is reported as stale, not as
/// indexed.
#[test]
fn restarts_retry_failed_fetches_and_report_stale_ones() {
    let _serial = common::serial();
    let s = stand();
    let orig = std::fs::read_to_string(&s.config).unwrap();
    let port = s._git.port;
    let url = |p: &str| format!("git://127.0.0.1:{port}/{p}");
    let tree = s.dir.path().join("tree");
    let two = [("late", url("late.git")), ("alpha", url("alpha.git"))];
    std::fs::write(&s.config, with_repos(&orig, &two)).unwrap();

    // 1. `late` does not exist yet: unserved, its fetch failed.
    let mut d = spawn(&s.config, &[]);
    let (e, unserved, _) = startup(&mut d);
    assert_eq!(unserved, BTreeSet::from([url("late.git")]), "{e}");
    {
        let ev = d.events.lock().unwrap();
        let u = ev
            .iter()
            .find(|v| v["event"] == "startup_unserved")
            .unwrap();
        assert_eq!(u["reason"], "fetch_failed", "{u}");
        assert!(!u["last_error"].as_str().unwrap().is_empty(), "{u}");
    }
    sigterm(&mut d);

    // 2. The cause is fixed, and the restart comes within the backoff
    //    (10 s): the first round still tries `late`, and it is served.
    let tree_s = tree.to_str().unwrap();
    git(&[
        "clone",
        "-q",
        "--bare",
        &format!("{tree_s}/alpha.git"),
        &format!("{tree_s}/late.git"),
    ]);
    let mut d = spawn(&s.config, &[]);
    let (e, unserved, _) = startup(&mut d);
    assert!(
        unserved.is_empty(),
        "late was not retried at the start: {e} {unserved:?}"
    );
    assert_eq!(e["unserved"], 0, "{e}");
    assert_eq!(e["stale"], 0, "{e}");
    sigterm(&mut d);

    // 3. A fresh stand polling every 1-2 s (saved schedules keep their
    //    old intervals): `alpha` disappears while the daemon runs, and its
    //    fetch fails.
    let s = stand();
    let orig = std::fs::read_to_string(&s.config).unwrap();
    let port = s._git.port;
    let url = |p: &str| format!("git://127.0.0.1:{port}/{p}");
    let tree = s.dir.path().join("tree");
    let token = s.token();
    let two = [("late", url("alpha-fork.git")), ("alpha", url("alpha.git"))];
    let t = with_repos(&orig, &two).replace(
        "[sync]\nmin_interval_s = 10\nmax_interval_s = 300\n",
        "[sync]\nmin_interval_s = 1\nmax_interval_s = 2\n",
    );
    assert!(t.contains("max_interval_s = 2\n"), "{t}");
    std::fs::write(&s.config, t).unwrap();
    let mut d = spawn(&s.config, &[]);
    startup(&mut d);
    let from = d.n_events();
    std::fs::rename(tree.join("alpha.git"), tree.join("alpha.moved")).unwrap();
    let alpha = url("alpha.git");
    d.wait_event(from, Duration::from_secs(60), |v| {
        v["event"] == "reconcile_failed" && v["repo"] == alpha.as_str()
    })
    .expect("alpha's fetch did not fail");
    sigterm(&mut d);

    // 4. Restart: alpha answers from the previous index, and is reported
    //    stale with its error, not as indexed.
    let mut d = spawn(&s.config, &[]);
    let (e, unserved, _) = startup(&mut d);
    assert!(unserved.is_empty(), "{unserved:?}");
    assert_eq!(e["stale"], 1, "{e}");
    let st = stale_of(&d);
    assert_eq!(st.len(), 1, "{st:?}");
    assert_eq!(st[0]["url"], alpha.as_str());
    assert!(!st[0]["last_error"].as_str().unwrap().is_empty());
    let q = d.query.lock().unwrap().clone();
    assert!(
        repos_hit(&q, &token, "HttpClient")
            .0
            .contains("local/alpha"),
        "alpha is not served from the previous index"
    );
    sigterm(&mut d);
}

/// Install review, round 3 (MEDIUM and LOW), end to end:
/// - a restart over more failing never-fetched repositories than
///   `STARTUP_RETRY_CAP` retries at most the cap in its first round; the
///   others are reported with their stored failure, `this_start: false`
///   and `next_try_s`;
/// - a quarantined repository (state set in the store, as a fetch over
///   the size cap leaves it; the cap is 50 GiB, too large to reach here)
///   is reported `quarantined` with its cause, not `not_fetched`.
#[test]
fn restarts_cap_the_retry_and_name_quarantine() {
    use lanternfish_daemon::sync::STARTUP_RETRY_CAP;
    let _serial = common::serial();
    let s = stand();
    let orig = std::fs::read_to_string(&s.config).unwrap();
    let port = s._git.port;
    let url = |p: &str| format!("git://127.0.0.1:{port}/{p}");
    let n = STARTUP_RETRY_CAP + 6;
    let mut repos: Vec<(String, String)> = (0..n)
        .map(|i| (format!("m{i:02}"), url(&format!("missing{i:02}.git"))))
        .collect();
    repos.push(("alpha".into(), url("alpha.git")));
    let refs: Vec<(&str, String)> = repos.iter().map(|(p, u)| (p.as_str(), u.clone())).collect();
    std::fs::write(&s.config, with_repos(&orig, &refs)).unwrap();

    // 1. Every missing repository fails on the first start.
    let mut d = spawn(&s.config, &[]);
    let (e, unserved, _) = startup(&mut d);
    assert_eq!(unserved.len(), n, "{e}");
    sigterm(&mut d);

    // 2. Restart inside the backoff: at most the cap are retried.
    let mut d = spawn(&s.config, &[]);
    let (e, unserved, _) = startup(&mut d);
    assert_eq!(unserved.len(), n, "{e}");
    {
        let ev = d.events.lock().unwrap();
        let i = ev
            .iter()
            .position(|v| v["event"] == "startup_indexed")
            .unwrap();
        let tried = ev[..i]
            .iter()
            .filter(|v| v["event"] == "reconcile_failed")
            .count();
        assert!(
            tried <= STARTUP_RETRY_CAP,
            "{tried} failing repositories were retried at the start"
        );
        let us: Vec<_> = ev[..i]
            .iter()
            .filter(|v| v["event"] == "startup_unserved")
            .collect();
        let earlier: Vec<_> = us.iter().filter(|v| v["this_start"] == false).collect();
        assert_eq!(earlier.len(), n - tried, "{us:?}");
        for v in &earlier {
            assert_eq!(v["reason"], "fetch_failed", "{v}");
            assert!(!v["last_error"].as_str().unwrap().is_empty(), "{v}");
            assert!(v["next_try_s"].as_u64().is_some(), "{v}");
        }
    }
    sigterm(&mut d);

    // 3. alpha quarantined in the store: reported as such.
    let cfg = lanternfish_daemon::config::Config::load(&s.config).unwrap();
    {
        let mut st = lanternfish_scm::store::Store::open(&cfg.store_path()).unwrap();
        let host = lanternfish_scm::model::HostId::new("local".to_string()).unwrap();
        for u in [url("alpha.git"), url("missing00.git")] {
            let rec = st
                .repos_for_host(&host)
                .unwrap()
                .into_iter()
                .find(|r| r.key.repo.as_str() == u)
                .unwrap();
            st.set_repo_state(
                &rec.key,
                lanternfish_scm::store::RepoState::Quarantined,
                "object bytes over cap",
                lanternfish_scm::model::UnixMillis::now(),
            )
            .unwrap();
        }
    }
    let mut d = spawn(&s.config, &[]);
    startup(&mut d);
    {
        let ev = d.events.lock().unwrap();
        let a = ev
            .iter()
            .find(|v| {
                (v["event"] == "startup_unserved" || v["event"] == "startup_stale")
                    && v["url"] == url("alpha.git").as_str()
            })
            .expect("alpha is not reported");
        // Its old refs still serve (quarantine keeps them): stale, with
        // the cause.
        assert_eq!(a["event"], "startup_stale", "{a}");
        assert!(
            a["last_error"].as_str().unwrap().contains("size cap"),
            "{a}"
        );
        // Never served: unserved, `quarantined`, with the cause.
        let m = ev
            .iter()
            .find(|v| v["event"] == "startup_unserved" && v["url"] == url("missing00.git").as_str())
            .expect("missing00 is not reported");
        assert_eq!(m["reason"], "quarantined", "{m}");
        assert!(m["cause"].as_str().unwrap().contains("size cap"), "{m}");
    }
    sigterm(&mut d);
}
