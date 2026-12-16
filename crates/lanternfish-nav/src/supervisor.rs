//! The supervisor and its worker pool (docs/design/nav.md §5).
//!
//! [`parse_all`] turns a list of `(grammar, content)` items into one
//! record each, in input order. With [`ParseBackend::Worker`] each item is
//! parsed in a worker process, one item in flight per worker:
//!
//! - a worker that dies, sends a malformed frame or passes the wall-clock
//!   backstop is killed, and the item is retried **once, alone, in a fresh
//!   worker**; a second failure records `crash` or `timeout` for that item.
//!   So a `crash` record is a function of the item alone, never of a batch
//!   neighbour or of what earlier items left in a worker's heap;
//! - workers are recycled every `recycle_after` items (`RLIMIT_CPU` is
//!   cumulative);
//! - **no count of failures changes any output** (review amendment A1):
//!   past `crash_storm_warn` crash and timeout records the supervisor sets
//!   [`ParseStats::crash_storm`] and logs a warning, nothing more;
//! - a failure of the supervisor itself (a worker cannot be spawned, a
//!   handshake mismatch, a fresh worker that dies before its handshake) is
//!   a [`NavInfraError`], distinct from every per-item status; callers
//!   decide what to publish (O20), never per item (A2).
//!
//! [`ParseBackend::InProcess`] runs the same `extract` in this process,
//! with no backstop: for unit tests, the leak suite and fuzzing.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::extract::extract;
use crate::lang::Grammar;
use crate::limits::NavLimits;
use crate::protocol::{read_handshake, read_response, write_request};
use crate::record::{NavRecord, Status};
use crate::scheme::{PROTOCOL, nav_scheme};
use crate::worker::WorkerArgs;

/// Test-only: read in the **parent** and passed to every worker as its
/// `--test-hook` argument (the worker's environment is empty). Compiled in
/// only with the `test-seams` feature (builds with test targets), like
/// lanternfish-index's `LANTERNFISH_TEST_CRASH_AT`; never read on the query
/// path.
#[cfg(feature = "test-seams")]
pub const TEST_HOOK_ENV: &str = "LANTERNFISH_TEST_NAV_WORKER";

/// Whether this build carries the worker test hooks (`test-seams`).
pub const TEST_SEAMS: bool = cfg!(feature = "test-seams");

/// The program the supervisor re-executes, and its leading arguments. The
/// caller decides: the CLI and the daemon pass their own `current_exe()`
/// and `__nav-worker`; tests pass the `lanternfish-nav-worker` helper. The
/// supervisor never calls `current_exe()` itself (in a test binary it is
/// the test harness).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerCommand {
    pub program: PathBuf,
    pub args: Vec<OsString>,
}

/// Worker-backend settings. None of these is part of the nav scheme.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerConfig {
    pub command: WorkerCommand,
    /// Worker processes (default `min(4, cores / 2)`, at least 1).
    pub workers: usize,
    /// Wall-clock backstop per item (default 10 s).
    pub backstop: Duration,
    /// Items per worker before it is recycled (default 1,000).
    pub recycle_after: u32,
    /// `RLIMIT_AS` in bytes, 0 for none (default 1 GiB; Linux only in
    /// effect, F20).
    pub memory_bytes: u64,
    /// `RLIMIT_CPU` in seconds, 0 for none (default: twice
    /// `recycle_after` backstops, plus a minute).
    pub cpu_secs: u64,
    /// Crash and timeout records past which the crash-storm warning is
    /// raised (default 64). Changes nothing that is built.
    pub crash_storm_warn: u64,
    /// How long a new worker has for its handshake (default 30 s).
    pub handshake_timeout: Duration,
    /// Test hook passed as `--test-hook` (default: `TEST_HOOK_ENV`). Only
    /// with the `test-seams` feature: other builds never pass it.
    pub test_hook: Option<String>,
}

impl WorkerConfig {
    /// The defaults for `command`.
    pub fn new(command: WorkerCommand) -> WorkerConfig {
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        let backstop = Duration::from_secs(10);
        let recycle_after = 1_000;
        WorkerConfig {
            command,
            workers: (cores / 2).clamp(1, 4),
            backstop,
            recycle_after,
            memory_bytes: 1 << 30,
            cpu_secs: cpu_ceiling(backstop, recycle_after),
            crash_storm_warn: 64,
            handshake_timeout: Duration::from_secs(30),
            #[cfg(feature = "test-seams")]
            test_hook: std::env::var(TEST_HOOK_ENV).ok().filter(|s| !s.is_empty()),
            #[cfg(not(feature = "test-seams"))]
            test_hook: None,
        }
    }

    /// The exact `Command` the pool spawns for one worker, with `cwd` as its
    /// working directory: cleared environment, piped stdio. Public so the
    /// environment and descriptor test runs precisely what the pool runs.
    pub fn spawn_command(&self, limits: &NavLimits, cwd: &Path) -> Command {
        let mut c = Command::new(&self.command.program);
        c.args(&self.command.args)
            .args(
                WorkerArgs {
                    limits: *limits,
                    memory_bytes: self.memory_bytes,
                    cpu_secs: self.cpu_secs,
                    test_hook: self.test_hook.clone(),
                }
                .to_args(),
            )
            .env_clear()
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        c
    }
}

/// `RLIMIT_CPU` well above `recycle_after` backstops, so it never trips on
/// an arbitrary item of a long-lived worker.
pub fn cpu_ceiling(backstop: Duration, recycle_after: u32) -> u64 {
    2 * u64::from(recycle_after) * backstop.as_secs().max(1) + 60
}

/// Where items are parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseBackend {
    /// Worker processes (production).
    Worker(WorkerConfig),
    /// This process, no backstop (tests, leak suite, fuzzing).
    InProcess,
}

/// One item to parse.
#[derive(Debug, Clone, Copy)]
pub struct ParseItem<'a> {
    pub grammar: Grammar,
    pub content: &'a [u8],
}

/// Counters for operators (`IndexStats.extra.nav` in slice 2). Never an
/// input to what is built.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParseStats {
    /// Records by status reason (`ok` for `Ok`).
    pub by_status: BTreeMap<&'static str, u64>,
    /// Worker processes started (including retries and recycling).
    pub worker_spawns: u64,
    /// Items retried alone in a fresh worker.
    pub retries: u64,
    /// Workers retired after `recycle_after` items.
    pub recycled: u64,
    /// More than `crash_storm_warn` crash and timeout records.
    pub crash_storm: bool,
}

/// What [`parse_all`] returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseOutput {
    /// One record per item, in input order.
    pub records: Vec<NavRecord>,
    /// Parse progress callbacks per item (0 when the parse never ran).
    pub parse_callbacks: Vec<u64>,
    pub stats: ParseStats,
}

/// A failure of the supervisor, not of an item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavInfraError {
    pub kind: InfraKind,
    /// Operator detail (never shown to a query caller).
    pub detail: String,
}

/// The kinds of [`NavInfraError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InfraKind {
    /// The worker program could not be started, or the work directory not
    /// created.
    Spawn,
    /// A worker reported another protocol or nav scheme.
    Handshake,
    /// A new worker died, or sent nothing in time, before its handshake.
    NoHandshake,
}

impl fmt::Display for NavInfraError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "nav worker pool failure ({:?}): {}",
            self.kind, self.detail
        )
    }
}

impl std::error::Error for NavInfraError {}

/// Parse every item. `Err` only for a supervisor failure; every per-item
/// outcome, including crashes and timeouts, is a record.
pub fn parse_all(
    backend: &ParseBackend,
    limits: &NavLimits,
    items: &[ParseItem<'_>],
) -> Result<ParseOutput, NavInfraError> {
    let mut out = match backend {
        ParseBackend::InProcess => {
            let mut records = Vec::with_capacity(items.len());
            let mut callbacks = Vec::with_capacity(items.len());
            for it in items {
                let ex = extract(it.grammar, it.content, limits);
                records.push(ex.record);
                callbacks.push(ex.parse_callbacks);
            }
            ParseOutput {
                records,
                parse_callbacks: callbacks,
                stats: ParseStats::default(),
            }
        }
        ParseBackend::Worker(cfg) => Pool::run(cfg, limits, items)?,
    };
    let mut failures = 0u64;
    for r in &out.records {
        *out.stats
            .by_status
            .entry(r.status.reason().unwrap_or("ok"))
            .or_default() += 1;
        if r.status.is_supervisor_only() {
            failures += 1;
        }
    }
    let warn_at = match backend {
        ParseBackend::Worker(cfg) => cfg.crash_storm_warn,
        ParseBackend::InProcess => u64::MAX,
    };
    if failures > warn_at {
        out.stats.crash_storm = true;
        eprintln!(
            "lanternfish nav: crash storm: {failures} crash/timeout records in one build \
             (warning only; nothing built or served changes; `index.nav.enabled = false` \
             removes the cost)"
        );
    }
    Ok(out)
}

/// Start the whole pool (`workers` processes), check every handshake, and
/// retire them: the **eager start** a build makes before it knows whether
/// any item needs a parse (docs/design/nav.md §18.5, LOW finding 5). A
/// pool that cannot start then fails every build that uses it, whether or
/// not its content (hidden content included) holds a parseable blob, so
/// the O20(a) stall is a function of the environment, not of the data.
/// No-op for [`ParseBackend::InProcess`].
///
/// What stays data-dependent (residual N-R7): respawns after a crash or a
/// timeout, and recycling, happen per item, so a spawn that fails only
/// later in the same build is reached more often with more (hidden)
/// items.
pub fn probe(backend: &ParseBackend, limits: &NavLimits) -> Result<(), NavInfraError> {
    let ParseBackend::Worker(cfg) = backend else {
        return Ok(());
    };
    let cwd = make_empty_dir().map_err(|e| NavInfraError {
        kind: InfraKind::Spawn,
        detail: format!("work directory: {e}"),
    })?;
    let pool = Pool {
        cfg,
        limits,
        scheme: nav_scheme(limits),
        cwd,
        next: AtomicUsize::new(0),
        abort: AtomicBool::new(false),
        spawns: AtomicU64::new(0),
        retries: AtomicU64::new(0),
        recycled: AtomicU64::new(0),
    };
    let mut started = Vec::with_capacity(cfg.workers.max(1));
    let mut res = Ok(());
    for _ in 0..cfg.workers.max(1) {
        match pool.spawn() {
            Ok(w) => started.push(w),
            Err(e) => {
                res = Err(e);
                break;
            }
        }
    }
    for w in started {
        w.retire();
    }
    let _ = std::fs::remove_dir(&pool.cwd);
    res
}

/// Shared pool state for one `parse_all` call.
struct Pool<'a> {
    cfg: &'a WorkerConfig,
    limits: &'a NavLimits,
    scheme: [u8; 32],
    cwd: PathBuf,
    next: AtomicUsize,
    abort: AtomicBool,
    spawns: AtomicU64,
    retries: AtomicU64,
    recycled: AtomicU64,
}

/// The outcome of one attempt at one item.
enum Attempt {
    Done(NavRecord, u64),
    Died,
    TimedOut,
}

impl<'a> Pool<'a> {
    fn run(
        cfg: &'a WorkerConfig,
        limits: &'a NavLimits,
        items: &[ParseItem<'_>],
    ) -> Result<ParseOutput, NavInfraError> {
        let mut records: Vec<Option<(NavRecord, u64)>> = vec![None; items.len()];
        // Over the file limit: no worker needed, and the result equals
        // `extract`'s pre-check (also too large to frame).
        let mut todo = Vec::with_capacity(items.len());
        for (i, it) in items.iter().enumerate() {
            if it.content.len() as u64 > u64::from(limits.max_file_bytes) {
                records[i] = Some((NavRecord::failed(Status::TooLarge), 0));
            } else {
                todo.push(i);
            }
        }
        let cwd = make_empty_dir().map_err(|e| NavInfraError {
            kind: InfraKind::Spawn,
            detail: format!("work directory: {e}"),
        })?;
        let pool = Pool {
            cfg,
            limits,
            scheme: nav_scheme(limits),
            cwd,
            next: AtomicUsize::new(0),
            abort: AtomicBool::new(false),
            spawns: AtomicU64::new(0),
            retries: AtomicU64::new(0),
            recycled: AtomicU64::new(0),
        };
        let results: Mutex<Vec<(usize, NavRecord, u64)>> = Mutex::new(Vec::new());
        let n = cfg.workers.max(1).min(todo.len().max(1));
        let outcome: Result<(), NavInfraError> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..n)
                .map(|_| s.spawn(|| pool.slot(items, &todo, &results)))
                .collect();
            let mut first_err = None;
            for h in handles {
                match h.join() {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        first_err.get_or_insert(e);
                    }
                    Err(_) => {
                        first_err.get_or_insert(NavInfraError {
                            kind: InfraKind::Spawn,
                            detail: "supervisor thread panicked".into(),
                        });
                    }
                }
            }
            first_err.map_or(Ok(()), Err)
        });
        let _ = std::fs::remove_dir(&pool.cwd);
        outcome?;
        for (i, rec, cb) in results.into_inner().expect("results lock") {
            records[i] = Some((rec, cb));
        }
        let mut out_records = Vec::with_capacity(items.len());
        let mut callbacks = Vec::with_capacity(items.len());
        for r in records {
            let (rec, cb) = r.expect("every item has a record");
            out_records.push(rec);
            callbacks.push(cb);
        }
        Ok(ParseOutput {
            records: out_records,
            parse_callbacks: callbacks,
            stats: ParseStats {
                worker_spawns: pool.spawns.load(Ordering::Relaxed),
                retries: pool.retries.load(Ordering::Relaxed),
                recycled: pool.recycled.load(Ordering::Relaxed),
                ..ParseStats::default()
            },
        })
    }

    /// One pool slot: takes items until none are left, one worker at a time.
    fn slot(
        &self,
        items: &[ParseItem<'_>],
        todo: &[usize],
        results: &Mutex<Vec<(usize, NavRecord, u64)>>,
    ) -> Result<(), NavInfraError> {
        let mut worker: Option<Worker> = None;
        let res = (|| {
            loop {
                if self.abort.load(Ordering::SeqCst) {
                    return Ok(());
                }
                let k = self.next.fetch_add(1, Ordering::SeqCst);
                let Some(&i) = todo.get(k) else {
                    return Ok(());
                };
                let (rec, cb) = self.one(&mut worker, items[i])?;
                results.lock().expect("results lock").push((i, rec, cb));
            }
        })();
        if res.is_err() {
            self.abort.store(true, Ordering::SeqCst);
        }
        if let Some(w) = worker.take() {
            w.retire();
        }
        res
    }

    /// One item: an attempt in the current worker, then (on failure) one
    /// retry alone in a fresh worker.
    fn one(
        &self,
        worker: &mut Option<Worker>,
        item: ParseItem<'_>,
    ) -> Result<(NavRecord, u64), NavInfraError> {
        if worker.is_none() {
            *worker = Some(self.spawn()?);
        }
        let w = worker.as_mut().expect("worker");
        match w.attempt(item, self.cfg.backstop) {
            Attempt::Done(rec, cb) => {
                self.after_success(worker);
                return Ok((rec, cb));
            }
            Attempt::Died | Attempt::TimedOut => {
                worker.take().expect("worker").kill();
            }
        }
        self.retries.fetch_add(1, Ordering::Relaxed);
        let mut fresh = self.spawn()?;
        match fresh.attempt(item, self.cfg.backstop) {
            Attempt::Done(rec, cb) => {
                *worker = Some(fresh);
                self.after_success(worker);
                Ok((rec, cb))
            }
            Attempt::Died => {
                fresh.kill();
                Ok((NavRecord::failed(Status::Crash), 0))
            }
            Attempt::TimedOut => {
                fresh.kill();
                let backstop_ms = u32::try_from(self.cfg.backstop.as_millis()).unwrap_or(u32::MAX);
                Ok((NavRecord::failed(Status::Timeout { backstop_ms }), 0))
            }
        }
    }

    fn after_success(&self, worker: &mut Option<Worker>) {
        let w = worker.as_mut().expect("worker");
        w.served += 1;
        if w.served >= self.cfg.recycle_after.max(1) {
            worker.take().expect("worker").retire();
            self.recycled.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Start a worker and check its handshake.
    fn spawn(&self) -> Result<Worker, NavInfraError> {
        self.spawns.fetch_add(1, Ordering::Relaxed);
        let mut child = self
            .cfg
            .spawn_command(self.limits, &self.cwd)
            .spawn()
            .map_err(|e| NavInfraError {
                kind: InfraKind::Spawn,
                detail: format!("{}: {e}", self.cfg.command.program.display()),
            })?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let (tx, rx) = mpsc::channel::<Msg>();
        let reader = std::thread::spawn(move || read_frames(stdout, tx));
        let stderr_tail = Arc::new(Mutex::new(VecDeque::new()));
        let tail = Arc::clone(&stderr_tail);
        let drain = std::thread::spawn(move || drain_stderr(stderr, &tail));
        let w = Worker {
            child,
            stdin: Some(stdin),
            rx,
            threads: vec![reader, drain],
            stderr_tail,
            seq: 0,
            served: 0,
        };
        match w.rx.recv_timeout(self.cfg.handshake_timeout) {
            Ok(Msg::Handshake(protocol, scheme)) => {
                if protocol != PROTOCOL || scheme != self.scheme {
                    w.kill();
                    return Err(NavInfraError {
                        kind: InfraKind::Handshake,
                        detail: format!(
                            "worker protocol {protocol} (want {PROTOCOL}), scheme {} (want {})",
                            hex8(&scheme),
                            hex8(&self.scheme)
                        ),
                    });
                }
                Ok(w)
            }
            Ok(_) | Err(_) => {
                let tail = w.stderr_text();
                w.kill();
                Err(NavInfraError {
                    kind: InfraKind::NoHandshake,
                    detail: format!("worker sent no handshake; stderr: {tail}"),
                })
            }
        }
    }
}

enum Msg {
    Handshake(u32, [u8; 32]),
    Response(crate::protocol::Response),
    Closed,
}

fn read_frames(stdout: std::process::ChildStdout, tx: Sender<Msg>) {
    let mut r = io::BufReader::new(stdout);
    match read_handshake(&mut r) {
        Ok((p, s)) => {
            if tx.send(Msg::Handshake(p, s)).is_err() {
                return;
            }
        }
        Err(_) => {
            let _ = tx.send(Msg::Closed);
            return;
        }
    }
    loop {
        match read_response(&mut r) {
            Ok(resp) => {
                if tx.send(Msg::Response(resp)).is_err() {
                    return;
                }
            }
            Err(_) => {
                let _ = tx.send(Msg::Closed);
                return;
            }
        }
    }
}

/// Keep the last 4 KiB of a worker's stderr (an undrained pipe would block
/// the worker and look like a timeout).
fn drain_stderr(mut stderr: std::process::ChildStderr, tail: &Mutex<VecDeque<u8>>) {
    use std::io::Read;
    let mut buf = [0u8; 4096];
    while let Ok(n) = stderr.read(&mut buf) {
        if n == 0 {
            return;
        }
        let mut t = tail.lock().expect("stderr tail");
        t.extend(&buf[..n]);
        let excess = t.len().saturating_sub(4096);
        t.drain(..excess);
    }
}

struct Worker {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<Msg>,
    threads: Vec<JoinHandle<()>>,
    stderr_tail: Arc<Mutex<VecDeque<u8>>>,
    seq: u64,
    served: u32,
}

impl Worker {
    /// Send one item and wait for its record, up to `backstop`. The write
    /// runs on its own thread, so a worker that stops reading cannot block
    /// the supervisor past the backstop either.
    fn attempt(&mut self, item: ParseItem<'_>, backstop: Duration) -> Attempt {
        self.seq += 1;
        let seq = self.seq;
        let Some(mut stdin) = self.stdin.take() else {
            return Attempt::Died;
        };
        let content = item.content.to_vec();
        let grammar = item.grammar;
        let (wtx, wrx) = mpsc::channel::<Option<ChildStdin>>();
        std::thread::spawn(move || {
            let ok = write_request(&mut stdin, seq, grammar, &content).is_ok();
            let _ = wtx.send(ok.then_some(stdin));
        });
        let deadline = Instant::now() + backstop;
        let msg = self.rx.recv_timeout(backstop);
        // The writer finishes once the worker has read the frame, or once
        // the worker is gone; never wait for it past the deadline.
        let left = deadline.saturating_duration_since(Instant::now());
        match wrx.recv_timeout(left) {
            Ok(Some(s)) => self.stdin = Some(s),
            Ok(None) => return Attempt::Died,
            Err(_) => {}
        }
        match msg {
            Ok(Msg::Response(resp)) => {
                if resp.seq != seq || self.stdin.is_none() {
                    return Attempt::Died;
                }
                match NavRecord::decode(&resp.record, item.content.len() as u64) {
                    Ok(rec) if !rec.status.is_supervisor_only() => {
                        Attempt::Done(rec, resp.parse_callbacks)
                    }
                    _ => Attempt::Died, // malformed: the caller kills the worker
                }
            }
            Ok(Msg::Handshake(..)) | Ok(Msg::Closed) => Attempt::Died,
            Err(RecvTimeoutError::Timeout) => Attempt::TimedOut,
            Err(RecvTimeoutError::Disconnected) => Attempt::Died,
        }
    }

    fn stderr_text(&self) -> String {
        let t = self.stderr_tail.lock().expect("stderr tail");
        let v: Vec<u8> = t.iter().copied().collect();
        String::from_utf8_lossy(&v).trim().to_string()
    }

    /// Kill and reap (see `Drop`).
    fn kill(self) {
        drop(self);
    }

    /// Close stdin (a clean end of input), give the worker a moment to
    /// exit, then kill it if it has not.
    fn retire(mut self) {
        self.stdin = None;
        let until = Instant::now() + Duration::from_secs(2);
        while Instant::now() < until {
            if let Ok(Some(_)) = self.child.try_wait() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Worker {
    /// A worker never outlives its handle: kill, reap, and join the reader
    /// and drain threads (they end on EOF once the process is gone).
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.stdin = None;
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

fn hex8(b: &[u8; 32]) -> String {
    b[..8].iter().map(|x| format!("{x:02x}")).collect()
}

/// An empty, private working directory for the workers.
fn make_empty_dir() -> io::Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    static N: AtomicU64 = AtomicU64::new(0);
    let base = std::env::temp_dir();
    loop {
        let p = base.join(format!(
            "lanternfish-nav-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        match std::fs::DirBuilder::new().mode(0o700).create(&p) {
            Ok(()) => return Ok(p),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}
