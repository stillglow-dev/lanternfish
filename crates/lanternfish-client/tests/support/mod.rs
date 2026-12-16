//! Shared by the client's tests: a small corpus of real git mirrors, an
//! index over it, the real server router on `127.0.0.1:0` (static tokens,
//! a `RefSetVisibility`), and an in-memory [`Sys`] that runs the client
//! in-process with captured stdout and stderr. Identities are
//! `@example.test`; nothing leaves loopback.

#![allow(dead_code)]

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use lanternfish_client::transport::{HttpTransport, Reply, Tls, Transport, TransportError};
use lanternfish_client::{Sys, run};
use lanternfish_core::{Engine, HashAlgo, Manifest, RefEntry, RepoEntry};
use lanternfish_index::SpikeEngine;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::http::{HttpConfig, router};
use lanternfish_server::principal::{Authenticator, StaticTokens, token_hash_hex};
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::visibility::{RefSetVisibility, Visibility};
use serde_json::{Value, json};

pub const ALICE: &str = "tok-alice-0123456789";
pub const BOB: &str = "tok-bob-0123456789";

/// `(path, content)`.
pub type Files = Vec<(&'static str, Vec<u8>)>;
/// `(repo id, default branch, [(branch, files)])`.
pub type RepoSpec = (&'static str, &'static str, Vec<(&'static str, Files)>);

pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "-c",
            "gc.autoDetach=false",
            "-c",
            "init.defaultBranch=main",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.quotePath=false",
        ])
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.test")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.test")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// One bare mirror per repo (one orphan commit per branch) under `root`.
pub fn make_corpus(root: &Path, specs: &[RepoSpec]) -> Manifest {
    let mut repos = Vec::new();
    for (id, default, branches) in specs {
        let name = id.replace('/', "_");
        let work = root.join("work").join(&name);
        std::fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "-q"]);
        for (branch, files) in branches {
            git(&work, &["checkout", "-q", "--orphan", branch]);
            let _ = Command::new("git")
                .current_dir(&work)
                .args(["rm", "-rq", "--cached", "."])
                .output();
            for entry in std::fs::read_dir(&work).unwrap() {
                let p = entry.unwrap().path();
                if p.file_name().is_some_and(|n| n != ".git") {
                    if p.is_dir() {
                        std::fs::remove_dir_all(&p).unwrap();
                    } else {
                        std::fs::remove_file(&p).unwrap();
                    }
                }
            }
            for (path, body) in files {
                let f = work.join(path);
                std::fs::create_dir_all(f.parent().unwrap()).unwrap();
                std::fs::write(&f, body).unwrap();
            }
            git(&work, &["add", "-A"]);
            git(&work, &["commit", "-qm", branch]);
        }
        let mirror = root.join(format!("{name}.git"));
        git(
            root,
            &[
                "clone",
                "-q",
                "--mirror",
                work.to_str().unwrap(),
                mirror.to_str().unwrap(),
            ],
        );
        git(
            &mirror,
            &["symbolic-ref", "HEAD", &format!("refs/heads/{default}")],
        );
        let mut refs: Vec<RefEntry> = branches
            .iter()
            .map(|(b, _)| {
                let full = format!("refs/heads/{b}");
                RefEntry {
                    commit: git(&mirror, &["rev-parse", &full]),
                    root_tree: git(&mirror, &["rev-parse", &format!("{full}^{{tree}}")]),
                    name: full,
                }
            })
            .collect();
        refs.sort_by(|a, b| a.name.cmp(&b.name));
        repos.push(RepoEntry {
            repo_id: id.to_string(),
            host: "h".into(),
            clone_url: format!("https://h.invalid/{name}.git"),
            mirror_path: mirror,
            hash_algo: HashAlgo::default(),
            default_branch: format!("refs/heads/{default}"),
            refs,
        });
    }
    let m = Manifest {
        format_version: 1,
        tier: "client".into(),
        repos,
    };
    m.validate().unwrap();
    m
}

/// `m` with only the refs `keep` accepts (repos left without refs dropped).
pub fn restrict(m: &Manifest, keep: impl Fn(&str, &str) -> bool) -> Manifest {
    let mut r = m.clone();
    for repo in &mut r.repos {
        let id = repo.repo_id.clone();
        repo.refs.retain(|rf| keep(&id, &rf.name));
    }
    r.repos.retain(|repo| !repo.refs.is_empty());
    r.validate().unwrap();
    r
}

pub fn build_index(m: &Manifest, dir: &Path) -> Arc<dyn IndexSnapshot> {
    std::fs::create_dir_all(dir).unwrap();
    SpikeEngine::legacy_d2().index(m, dir).unwrap();
    Arc::new(SpikeSnapshot::open(m, dir, 1).unwrap())
}

/// A temp directory under the target's tmp dir (removed on drop).
pub fn tmp() -> tempfile::TempDir {
    tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap()
}

/// alice and bob as static tokens.
pub fn tokens() -> Arc<dyn Authenticator> {
    let t = json!({"tokens": [
        {"blake3": token_hash_hex(ALICE), "principal": {"id": "alice", "display": "alice@example.test"}},
        {"blake3": token_hash_hex(BOB), "principal": {"id": "bob", "display": "bob@example.test"}},
    ]});
    Arc::new(StaticTokens::from_json_str(&t.to_string()).unwrap())
}

pub fn visibility(rules: serde_json::Value) -> Arc<dyn Visibility> {
    Arc::new(
        RefSetVisibility::from_json_str(&rules.to_string(), ManualClock::fixed().now()).unwrap(),
    )
}

pub fn core(snap: &Arc<dyn IndexSnapshot>, vis: Arc<dyn Visibility>) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(snap.clone())),
        vis,
        Arc::new(ManualClock::fixed()),
        CoreConfig::default(),
    )
}

/// Serve `core` on `127.0.0.1:0`; returns the base URL.
pub fn serve(core: Core, cfg: HttpConfig) -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let app = router(Arc::new(core), tokens(), &cfg);
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let l = tokio::net::TcpListener::from_std(l).unwrap();
            axum::serve(l, app).await.unwrap();
        });
    });
    format!("http://{addr}")
}

/// One request the client made: `(method, url, body)`, with the token
/// replaced by `<token>`.
pub type Logged = (String, String, String);

/// A transport that records every request, then forwards it.
#[derive(Debug)]
pub struct Recording {
    pub inner: Box<dyn Transport>,
    pub log: Arc<Mutex<Vec<Logged>>>,
}

impl Transport for Recording {
    fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, String)],
        body: Option<&[u8]>,
    ) -> Result<Reply, TransportError> {
        self.log.lock().unwrap().push((
            method.to_string(),
            url.to_string(),
            body.map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_default(),
        ));
        self.inner.request(method, url, headers, body)
    }
}

/// An in-memory system: environment, captured output, a terminal flag.
#[derive(Debug, Default)]
pub struct Mem {
    pub env: HashMap<String, String>,
    pub out: Vec<u8>,
    pub err: Vec<u8>,
    pub tty: bool,
    /// Is stderr a terminal?
    pub err_tty: bool,
    pub log: Arc<Mutex<Vec<Logged>>>,
    pub sleeps: Vec<Duration>,
    /// A transport to use instead of HTTP.
    pub fake: Option<Arc<dyn Transport>>,
    pub opened: Arc<Mutex<Vec<String>>>,
    /// stdout as a pipe whose reader goes away after `cap` bytes (`head`).
    pub pipe: Option<Pipe>,
    /// Standard input.
    pub input: std::io::Cursor<Vec<u8>>,
    /// Is standard input a terminal?
    pub input_tty: bool,
    /// Every TLS policy a transport was made with.
    pub tls_seen: Arc<Mutex<Vec<Tls>>>,
}

/// A pipe that takes `cap` bytes, then fails every write with EPIPE.
#[derive(Debug, Default)]
pub struct Pipe {
    pub cap: usize,
    pub buf: Vec<u8>,
}

impl Write for Pipe {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        let room = self.cap - self.buf.len();
        if room == 0 {
            return Err(std::io::ErrorKind::BrokenPipe.into());
        }
        let n = room.min(b.len());
        self.buf.extend_from_slice(&b[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Debug)]
struct Shared(Arc<dyn Transport>);
impl Transport for Shared {
    fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, String)],
        body: Option<&[u8]>,
    ) -> Result<Reply, TransportError> {
        self.0.request(method, url, headers, body)
    }
}

impl Sys for Mem {
    fn var(&self, k: &str) -> Option<String> {
        self.env.get(k).cloned()
    }
    fn out(&mut self) -> &mut dyn Write {
        match &mut self.pipe {
            Some(p) => p,
            None => &mut self.out,
        }
    }
    fn err(&mut self) -> &mut dyn Write {
        &mut self.err
    }
    fn out_is_tty(&self) -> bool {
        self.tty
    }
    fn err_is_tty(&self) -> bool {
        self.err_tty
    }
    fn transport(&self, tls: &Tls) -> Result<Box<dyn Transport>, TransportError> {
        self.tls_seen.lock().unwrap().push(tls.clone());
        let inner: Box<dyn Transport> = match &self.fake {
            Some(f) => Box::new(Shared(f.clone())),
            None => Box::new(HttpTransport::with_tls(tls)?),
        };
        Ok(Box::new(Recording {
            inner,
            log: self.log.clone(),
        }))
    }
    fn input(&mut self) -> &mut dyn std::io::BufRead {
        &mut self.input
    }
    fn input_is_tty(&self) -> bool {
        self.input_tty
    }
    fn sleep(&mut self, d: Duration) {
        self.sleeps.push(d);
    }
    fn open_browser(&mut self, url: &str) -> bool {
        self.opened.lock().unwrap().push(url.to_string());
        false
    }
}

/// The result of one client run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ran {
    pub code: i32,
    pub out: Vec<u8>,
    pub err: Vec<u8>,
    pub requests: Vec<Logged>,
}

impl Ran {
    pub fn out(&self) -> String {
        String::from_utf8_lossy(&self.out).into_owned()
    }
    pub fn err(&self) -> String {
        String::from_utf8_lossy(&self.err).into_owned()
    }
}

/// Run `lfrg ARGS` against `server` with `token`, piped (`tty: false`) or on
/// a terminal.
pub fn lfrg(server: &str, token: &str, tty: bool, args: &[&str]) -> Ran {
    let mut sys = Mem {
        tty,
        ..Mem::default()
    };
    sys.env.insert("LANTERNFISH_SERVER".into(), server.into());
    sys.env.insert("LANTERNFISH_TOKEN".into(), token.into());
    lfrg_with(&mut sys, args)
}

pub fn lfrg_with(sys: &mut Mem, args: &[&str]) -> Ran {
    let mut argv = vec!["lfrg".to_string()];
    argv.extend(args.iter().map(|s| s.to_string()));
    let code = run(argv, sys);
    if let Some(p) = &mut sys.pipe {
        sys.out.append(&mut p.buf);
    }
    let requests = std::mem::take(&mut *sys.log.lock().unwrap());
    Ran {
        code,
        out: std::mem::take(&mut sys.out),
        err: std::mem::take(&mut sys.err),
        requests,
    }
}

/// A home for config and token files, as the client's `XDG_CONFIG_HOME`.
pub fn config_home(dir: &Path) -> PathBuf {
    let p = dir.join("config");
    std::fs::create_dir_all(&p).unwrap();
    p
}

// ---- Scripted envelopes (exit_codes.rs, positional_legs.rs) ----

/// Replies in order; records each request body.
#[derive(Debug)]
pub struct Script {
    pub replies: Mutex<Vec<Reply>>,
    pub bodies: Mutex<Vec<Value>>,
}

impl Transport for Script {
    fn request(
        &self,
        _method: &str,
        _url: &str,
        _headers: &[(&str, String)],
        body: Option<&[u8]>,
    ) -> Result<Reply, TransportError> {
        self.bodies.lock().unwrap().push(
            body.map(|b| serde_json::from_slice(b).unwrap())
                .unwrap_or(Value::Null),
        );
        let mut r = self.replies.lock().unwrap();
        assert!(
            !r.is_empty(),
            "the client asked for more pages than scripted"
        );
        Ok(r.remove(0))
    }
}

pub fn ok(v: Value) -> Reply {
    Reply {
        status: 200,
        headers: vec![],
        body: v.to_string().into_bytes(),
    }
}

pub fn status(code: u16, v: Value, headers: Vec<(&str, &str)>) -> Reply {
    Reply {
        status: code,
        headers: headers
            .into_iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect(),
        body: v.to_string().into_bytes(),
    }
}

pub fn row(path: &str) -> Value {
    json!({"repo": "h/r", "ref": "refs/heads/main", "path": path, "indexed_commit": "c",
           "match_count": 1, "lines": [[1, "x hit"]], "spans": [[[2, 5]]]})
}

/// An envelope.
pub fn env(
    rows: Vec<Value>,
    complete: bool,
    trunc: Option<Value>,
    skipped: Vec<Value>,
    cursor: Option<&str>,
) -> Value {
    json!({"complete": complete, "truncation_reason": trunc, "skipped": skipped,
           "cursor": cursor, "generation": "v1:g", "snapshot": "lfs1.s",
           "perm_as_of": "2026-01-01T00:00:00Z", "index_lag_s": null, "results": rows})
}

pub fn run_script(
    replies: Vec<Reply>,
    tty: bool,
    args: &[&str],
) -> (Ran, Vec<Value>, Vec<std::time::Duration>) {
    run_script_err(replies, tty, false, args)
}

pub fn run_script_err(
    replies: Vec<Reply>,
    tty: bool,
    err_tty: bool,
    args: &[&str],
) -> (Ran, Vec<Value>, Vec<std::time::Duration>) {
    let s = Arc::new(Script {
        replies: Mutex::new(replies),
        bodies: Mutex::new(vec![]),
    });
    let mut sys = Mem {
        tty,
        err_tty,
        fake: Some(s.clone()),
        ..Mem::default()
    };
    sys.env
        .insert("LANTERNFISH_SERVER".into(), "https://s.example.test".into());
    sys.env
        .insert("LANTERNFISH_TOKEN".into(), "SECRET-TOKEN-VALUE".into());
    let r = lfrg_with(&mut sys, args);
    let bodies = s.bodies.lock().unwrap().clone();
    (r, bodies, sys.sleeps.clone())
}

// ---- Fixture directories removed at exit (R41) ----
//
// The same atexit pattern as lanternfish-server's
// `tests/support/fixture_dir.rs`: a server fixture kept for the process's
// life is never dropped, so its directory is recorded and removed from an
// `atexit(3)` handler. Set `LANTERNFISH_KEEP_FIXTURES` to keep them.

/// Directories this process keeps with [`till_exit`].
static MADE: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
static REGISTER: Once = Once::new();

// atexit(3), declared here as `e2e_generations.rs` declares kill(2).
#[allow(unsafe_code)]
unsafe extern "C" {
    fn atexit(cb: extern "C" fn()) -> i32;
}

/// Registers the exit handler once.
fn register() {
    REGISTER.call_once(|| {
        // SAFETY: `remove_made` takes no arguments, returns nothing and
        // does not unwind (its body runs under `catch_unwind`).
        #[allow(unsafe_code)]
        let rc = unsafe { atexit(remove_made) };
        assert_eq!(rc, 0, "atexit");
    });
}

/// `dir` lies strictly inside the cargo target's tmp directory, the only
/// place test directories are made ([`tmp`]).
fn removable(dir: &Path) -> bool {
    let (Ok(dir), Ok(root)) = (
        dir.canonicalize(),
        Path::new(env!("CARGO_TARGET_TMPDIR")).canonicalize(),
    ) else {
        return false;
    };
    dir != root && dir.starts_with(&root)
}

extern "C" fn remove_made() {
    // Nothing may unwind out of an `extern "C"` function (that aborts the
    // process, failing a green run): a panic here is caught and dropped.
    let _ = std::panic::catch_unwind(|| {
        if std::env::var_os("LANTERNFISH_KEEP_FIXTURES").is_some() {
            return;
        }
        // Never wait at exit: a thread that held the lock is gone or stuck.
        let Ok(made) = MADE.try_lock() else {
            return;
        };
        for dir in made.iter() {
            if removable(dir) {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    });
}

/// Keeps `dir` for the rest of the process and removes it at exit (in
/// place of `std::mem::forget`, which leaks it).
pub fn till_exit(dir: tempfile::TempDir) -> PathBuf {
    register();
    let kept = dir.keep();
    MADE.lock().unwrap().push(kept.clone());
    kept
}
