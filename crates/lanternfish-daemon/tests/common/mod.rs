//! Shared helpers for the daemon's pipeline tests: fixture bare remotes
//! written with git plumbing (synthetic `@example.test` identity, fixed
//! dates), a localhost `git daemon` serving them over `git://`, and HTTP
//! helpers for the query and operator listeners. No network beyond
//! 127.0.0.1.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

fn ident(cmd: &mut Command) -> &mut Command {
    cmd.env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.test")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.test")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
}

fn run(mut cmd: Command, stdin: Option<&[u8]>) -> String {
    ident(&mut cmd)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn git");
    if let Some(b) = stdin {
        child.stdin.take().unwrap().write_all(b).unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{:?}: {}",
        cmd.get_args().collect::<Vec<_>>(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A bare fixture remote, written with plumbing only.
#[derive(Debug, Clone)]
pub struct Remote {
    pub dir: PathBuf,
}

impl Remote {
    pub fn init(dir: &Path) -> Self {
        std::fs::create_dir_all(dir).unwrap();
        let mut cmd = lanternfish_core::git::hardened_git();
        cmd.args(["init", "-q", "--bare", "-b", "main"]).arg(dir);
        run(cmd, None);
        Remote {
            dir: dir.to_path_buf(),
        }
    }

    fn git(&self) -> Command {
        lanternfish_core::git::git_cmd(&self.dir)
    }

    /// A commit whose tree holds exactly `files` (flat names).
    pub fn commit(&self, parent: Option<&str>, files: &[(&str, &str)]) -> String {
        let mut tree = String::new();
        let mut files: Vec<_> = files.to_vec();
        files.sort();
        for (name, body) in files {
            let mut c = self.git();
            c.args(["hash-object", "-w", "--stdin"]);
            let oid = run(c, Some(body.as_bytes()));
            tree.push_str(&format!("100644 blob {oid}\t{name}\n"));
        }
        let mut c = self.git();
        c.arg("mktree");
        let t = run(c, Some(tree.as_bytes()));
        let mut c = self.git();
        c.args(["commit-tree", &t, "-m", "fixture"]);
        if let Some(p) = parent {
            c.args(["-p", p]);
        }
        run(c, None)
    }

    /// A commit whose listing is over the bounds of one listing in entries
    /// and in path bytes, with names a fetch accepts.
    pub fn commit_too_large_to_list(&self, parent: Option<&str>) -> String {
        let mut c = self.git();
        c.args(["hash-object", "-w", "--stdin"]);
        let blob = run(c, Some(b"x"));
        let mut entry = format!("100644 blob {blob}");
        for _ in 0..7 {
            let listing: String = (0..10)
                .map(|i| format!("{entry}\t{i}{}\n", "n".repeat(4_000)))
                .collect();
            let mut c = self.git();
            c.arg("mktree");
            entry = format!("040000 tree {}", run(c, Some(listing.as_bytes())));
        }
        let tree = entry.rsplit(' ').next().unwrap();
        let mut c = self.git();
        c.args(["commit-tree", tree, "-m", "fixture"]);
        if let Some(p) = parent {
            c.args(["-p", p]);
        }
        run(c, None)
    }

    /// An annotated tag object for `commit`.
    pub fn annotated_tag(&self, name: &str, commit: &str) -> String {
        let body = format!(
            "object {commit}\ntype commit\ntag {name}\ntagger Fixture <fixture@example.test> 1700000000 +0000\n\nfixture tag\n"
        );
        let mut c = self.git();
        c.arg("mktag");
        run(c, Some(body.as_bytes()))
    }

    pub fn set_ref(&self, name: &str, oid: &str) {
        let mut c = self.git();
        c.args(["update-ref", name, oid]);
        run(c, None);
    }

    pub fn delete_ref(&self, name: &str) {
        let mut c = self.git();
        c.args(["update-ref", "-d", name]);
        run(c, None);
    }

    pub fn set_head(&self, name: &str) {
        let mut c = self.git();
        c.args(["symbolic-ref", "HEAD", name]);
        run(c, None);
    }

    /// Ref name → oid (as stored, not peeled).
    pub fn refs(&self) -> BTreeMap<String, String> {
        let mut c = self.git();
        c.args(["for-each-ref", "--format=%(refname) %(objectname)"]);
        run(c, None)
            .lines()
            .filter_map(|l| l.split_once(' '))
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }
}

/// `git daemon` serving every bare repo under `root` on 127.0.0.1.
pub struct GitDaemon {
    child: Child,
    pub port: u16,
}

impl GitDaemon {
    pub fn start(root: &Path) -> Self {
        for _ in 0..20 {
            let port = TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let mut cmd = Command::new(lanternfish_core::git::git_binary());
            lanternfish_core::git::scrub_env(&mut cmd);
            // Its own process group: `git daemon` runs `git-daemon` as a
            // child, and drop must take both.
            {
                use std::os::unix::process::CommandExt;
                cmd.process_group(0);
            }
            let child = cmd
                .arg("daemon")
                .arg("--reuseaddr")
                .arg("--export-all")
                .arg(format!("--base-path={}", root.display()))
                .arg("--listen=127.0.0.1")
                .arg(format!("--port={port}"))
                .arg(root)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("git daemon");
            let mut d = GitDaemon { child, port };
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if let Ok(Some(_)) = d.child.try_wait() {
                    break;
                }
                if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                    return d;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = d.child.kill();
            let _ = d.child.wait();
        }
        panic!("git daemon did not start");
    }

    pub fn url(&self, name: &str) -> String {
        format!("git://127.0.0.1:{}/{name}", self.port)
    }
}

impl Drop for GitDaemon {
    fn drop(&mut self) {
        kill_group(&mut self.child);
    }
}

/// SIGKILL a child's whole process group and reap the child.
pub fn kill_group(child: &mut Child) {
    // kill(2) on the group, no `kill` binary from PATH (TM-G9).
    let _ = lanternfish_scm::gitx::signal_group(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

/// SIGTERM one child (not its group) through kill(2), never a `kill`
/// binary from PATH (TM-G9; the slim Linux builder has none). Panics,
/// with the OS error, when the signal cannot be sent.
pub fn send_sigterm(child: &Child) {
    let pid = libc::pid_t::try_from(child.id()).expect("child pid fits pid_t");
    // kill(0) or kill(1) would signal the caller's group or init.
    assert!(pid > 1, "refusing to signal pid {pid}");
    // SAFETY: kill(2) takes plain integers and touches no memory; the
    // target is a range-checked pid (> 1) of a child this test spawned.
    #[allow(unsafe_code)]
    let r = unsafe { libc::kill(pid, libc::SIGTERM) };
    let err = std::io::Error::last_os_error();
    assert_eq!(r, 0, "kill({pid}, SIGTERM) failed: {err}");
}

/// Tests in one binary that start long-lived processes take this lock:
/// on macOS a child spawned while another thread's pipe is still
/// inheritable can keep that pipe open (no atomic `pipe2`), which would
/// stall the other thread's `wait_with_output` until the child exits.
pub static SERIAL: Mutex<()> = Mutex::new(());

pub fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn private_file(p: &Path, body: &str) {
    std::fs::write(p, body).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)).unwrap();
}

pub fn hash(t: &str) -> String {
    blake3::hash(t.as_bytes()).to_hex().to_string()
}

/// One HTTP/1.1 request; `(status, body)`.
pub fn request(
    addr: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: &[u8],
) -> (u16, Vec<u8>) {
    request_with(addr, method, path, token, &[], body)
}

/// [`request`] with extra headers.
pub fn request_with(
    addr: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, Vec<u8>) {
    let (st, _, b) = request_full(addr, method, path, token, headers, body);
    (st, b)
}

/// [`request_with`], also returning the response headers (lowercased
/// names, in order) without `date`, which varies by the second.
pub fn request_full(
    addr: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    if let Some(t) = token {
        req.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("Content-Type: application/json\r\n");
    req.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    // One write: a server that answers (e.g. 401) before reading the body
    // and closes would otherwise RST a body that arrives late, and the
    // client loses the response (ECONNRESET on read).
    let mut out = req.into_bytes();
    out.extend_from_slice(body);
    s.write_all(&out).unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).unwrap();
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8(raw[..end].to_vec()).unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    let mut body = raw[end + 4..].to_vec();
    if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        let mut out = Vec::new();
        let mut b = &body[..];
        loop {
            let nl = b.windows(2).position(|w| w == b"\r\n").unwrap();
            let n =
                usize::from_str_radix(std::str::from_utf8(&b[..nl]).unwrap().trim(), 16).unwrap();
            b = &b[nl + 2..];
            if n == 0 {
                break;
            }
            out.extend_from_slice(&b[..n]);
            b = &b[n + 2..];
        }
        body = out;
    }
    let hs = head
        .split("\r\n")
        .skip(1)
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .filter(|(k, _)| k != "date")
        .collect();
    (status, hs, body)
}

pub fn tool(addr: &str, token: &str, name: &str, args: Value) -> (u16, Value) {
    let (st, b) = request(
        addr,
        "POST",
        &format!("/v1/tools/{name}"),
        Some(token),
        args.to_string().as_bytes(),
    );
    (st, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

/// One MCP JSON-RPC message to `/mcp` (stateless, JSON responses);
/// `(status, parsed body)`.
pub fn mcp(addr: &str, token: Option<&str>, msg: &Value) -> (u16, Value) {
    let mut h = vec![("Accept", "application/json, text/event-stream")];
    if msg["method"] != "initialize" {
        h.push(("MCP-Protocol-Version", "2025-06-18"));
    }
    let (st, b) = request_with(addr, "POST", "/mcp", token, &h, msg.to_string().as_bytes());
    (st, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

/// A running daemon child with its stderr log captured.
pub struct Daemon {
    pub child: Child,
    pub log: Arc<Mutex<String>>,
    pub query: Arc<Mutex<String>>,
    pub ops: Arc<Mutex<String>>,
    /// `event` field of every JSON log line, in order.
    pub events: Arc<Mutex<Vec<Value>>>,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_lanternfish-daemon")
}

/// The daemon refuses a `data_dir` others can read (TM-G7). Fixture
/// worlds build theirs with `create_dir_all` (0755), so the spawn helpers
/// make the configured `data_dir` 0700 when it exists.
pub fn private_data_dir(config: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let text = std::fs::read_to_string(config).unwrap();
    let Some(line) = text
        .lines()
        .find(|l| l.trim_start().starts_with("data_dir"))
    else {
        return;
    };
    let p = line.split('"').nth(1).expect("data_dir = \"...\"");
    if Path::new(p).is_dir() {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
}

/// Start `lanternfish-daemon run` without waiting for anything.
pub fn spawn(config: &Path, envs: &[(&str, String)]) -> Daemon {
    spawn_with(config, envs, false)
}

/// [`spawn`], with the daemon leading a process group of its own, so that
/// [`Daemon::kill9_group`] takes the gits it started with it, as a cgroup
/// kill would. Outside the group stay only children that make their own
/// (the advertisement probe's `git ls-remote`, which has its deadline).
pub fn spawn_grouped(config: &Path, envs: &[(&str, String)]) -> Daemon {
    spawn_with(config, envs, true)
}

fn spawn_with(config: &Path, envs: &[(&str, String)], group: bool) -> Daemon {
    private_data_dir(config);
    let mut cmd = Command::new(bin());
    if group {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd.args(["run", "--config"])
        .arg(config)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    let log = Arc::new(Mutex::new(String::new()));
    let events = Arc::new(Mutex::new(Vec::new()));
    let query = Arc::new(Mutex::new(String::new()));
    let ops = Arc::new(Mutex::new(String::new()));
    let err = child.stderr.take().unwrap();
    let (sink, ev, q, o) = (log.clone(), events.clone(), query.clone(), ops.clone());
    std::thread::spawn(move || {
        for line in BufReader::new(err).lines() {
            let Ok(line) = line else { break };
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                if v["event"] == "listening" {
                    let addr = v["addr"].as_str().unwrap_or("").to_string();
                    if v["listener"] == "query" {
                        *q.lock().unwrap() = addr;
                    } else {
                        *o.lock().unwrap() = addr;
                    }
                }
                ev.lock().unwrap().push(v);
            }
            let mut l = sink.lock().unwrap();
            l.push_str(&line);
            l.push('\n');
        }
    });
    Daemon {
        child,
        log,
        query,
        ops,
        events,
    }
}

impl Daemon {
    /// Wait for the query listener; panics with the log on timeout or exit.
    pub fn wait_query(&mut self, within: Duration) -> String {
        let deadline = Instant::now() + within;
        loop {
            let q = self.query.lock().unwrap().clone();
            if !q.is_empty() {
                return q;
            }
            if let Ok(Some(st)) = self.child.try_wait() {
                panic!("daemon exited ({st}):\n{}", self.log.lock().unwrap());
            }
            assert!(
                Instant::now() < deadline,
                "daemon did not serve:\n{}",
                self.log.lock().unwrap()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Wait until a log event satisfies `f` (counting from `from`); returns
    /// its index.
    pub fn wait_event(
        &mut self,
        from: usize,
        within: Duration,
        f: impl Fn(&Value) -> bool,
    ) -> Option<usize> {
        let deadline = Instant::now() + within;
        loop {
            {
                let ev = self.events.lock().unwrap();
                if let Some(i) = ev.iter().skip(from).position(&f) {
                    return Some(from + i);
                }
            }
            if Instant::now() >= deadline {
                return None;
            }
            if let Ok(Some(_)) = self.child.try_wait() {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Wait for the query listener to bind (event `bound`, before it
    /// serves); returns its address.
    pub fn wait_bound(&mut self, within: Duration) -> String {
        let i = self
            .wait_event(0, within, |v| {
                v["event"] == "bound" && v["listener"] == "query"
            })
            .unwrap_or_else(|| panic!("query listener not bound:\n{}", self.log.lock().unwrap()));
        self.events.lock().unwrap()[i]["addr"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// The operator listener's address, once bound.
    pub fn wait_ops(&mut self, within: Duration) -> String {
        eventually(within, "ops listener", || {
            let o = self.ops.lock().unwrap().clone();
            (!o.is_empty()).then_some(o)
        })
    }

    pub fn n_events(&self) -> usize {
        self.events.lock().unwrap().len()
    }

    /// SIGKILL and reap.
    pub fn kill9(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// SIGKILL the whole process group of a daemon started with
    /// [`spawn_grouped`] (the daemon and every git still in its group, in
    /// one kill(2), never `pkill` from PATH: TM-G9), then reap the daemon.
    /// ESRCH, nothing left to signal, is fine; any other failure panics,
    /// since orphaned gits would hold locks the next start then meets.
    pub fn kill9_group(&mut self) {
        let pgid = libc::pid_t::try_from(self.child.id()).expect("daemon pid fits pid_t");
        // kill(-0) or kill(-1) would signal the caller's group or everything.
        assert!(pgid > 1, "refusing to signal group {pgid}");
        // SAFETY: kill(2) takes plain integers and touches no memory; the
        // target is the negated, range-checked group id (> 1) of a daemon
        // this test spawned as a group leader and has not reaped yet.
        #[allow(unsafe_code)]
        let r = unsafe { libc::kill(-pgid, libc::SIGKILL) };
        if r != 0 {
            let err = std::io::Error::last_os_error();
            assert_eq!(
                err.raw_os_error(),
                Some(libc::ESRCH),
                "kill(-{pgid}, SIGKILL) failed: {err}"
            );
        }
        let _ = self.child.wait();
    }
}

/// Poll `f` until it returns `Some`, or panic with `what`.
pub fn eventually<T>(within: Duration, what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + within;
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// What the sync role writes from the config at its start (registered
/// hosts, operator links, explicit grants), for tests that run a
/// serve-only process over a seeded store: since review M3
/// (perm-freshness) only a sync-role process writes them.
pub fn apply_config_identity(config: &Path) {
    let cfg = lanternfish_daemon::config::Config::load(config).unwrap();
    let mut st = lanternfish_scm::store::Store::open(&cfg.store_path()).unwrap();
    lanternfish_daemon::identity::apply(
        &mut st,
        &cfg,
        &lanternfish_daemon::identity::NoResolver,
        lanternfish_scm::model::UnixMillis::now(),
    )
    .unwrap();
}

/// For a test that mounts: runs the test `name` of this binary again, alone,
/// where it may mount (a user and mount namespace of its own), and gives
/// `false`; `true` in that second run. Where the system has no such
/// namespaces the test says so and checks nothing.
pub fn may_mount(name: &str) -> bool {
    const INSIDE: &str = "LANTERNFISH_TEST_MAY_MOUNT";
    if std::env::var_os(INSIDE).is_some() {
        return true;
    }
    let unshare = |cmd: &Path, args: &[&str]| {
        let mut c = Command::new("unshare");
        c.arg("-Urm").arg(cmd).args(args).env(INSIDE, "1").output()
    };
    if !unshare(Path::new("true"), &[]).is_ok_and(|o| o.status.success()) {
        eprintln!("{name}: NOT CHECKED, this system has no unprivileged mounts");
        return false;
    }
    let exe = std::env::current_exe().unwrap();
    let out = unshare(&exe, &["--exact", name, "--nocapture"]).unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && text.contains("1 passed"),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    false
}

/// Bind `from` over `to` (see [`may_mount`]): the same file system, so that
/// only the mount tells the two apart.
pub fn bind(from: &Path, to: &Path) {
    let st = Command::new("mount")
        .arg("--bind")
        .args([from, to])
        .status();
    assert!(st.unwrap().success());
}
