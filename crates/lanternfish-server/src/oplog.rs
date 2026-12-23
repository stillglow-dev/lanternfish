//! The cause of an `internal` answer, for the operator log only (R67,
//! `status/rollback.md` §4 item 4).
//!
//! A tool answers `internal` (fail closed, the same body for every cause)
//! when a store or an index read fails under it. Before R67 the cause was
//! dropped, so a fleet-wide `internal` (a store row a rolled-back release
//! cannot read, a damaged store) had no cause anywhere. Now each such
//! mapping calls [`internal_cause`] first.
//!
//! **What a line may carry.** A caller triggers these lines (by asking),
//! and a log may feed alerting a caller can see. So a line carries only:
//! the fixed event `internal_error`, a fixed `site` (where the mapping
//! is), a fixed `kind` (a closed set, from [`Cause`]) and, only when the
//! error's own text is fixed operator-facing text with no name in it (a
//! schema version, a journal mode), that text. Never the query, a repo,
//! ref, path or principal name, or token material: the error texts that
//! can carry a name (`corrupt row: repo key …`, `unknown repo …`, SQLite
//! and git messages, mirror paths) are never logged. No metric is labelled
//! with anything but fixed values. The answer itself is unchanged.
//!
//! **Bound.** One line per `(site, kind)` at most every
//! [`INTERVAL`]; the next line says how many were `suppressed` in between.
//! Sites and kinds are `&'static str` from fixed sets, so the state is
//! bounded too.
//!
//! **No timing signal.** An admitted line costs its caller what a
//! suppressed one does, near enough: it is handed to a logger thread with
//! a non-blocking `try_send` on a bounded queue ([`QUEUE_LEN`]), and a full
//! queue counts the line as suppressed. The caller never waits on the
//! sink, so it cannot time whether another principal hit the same
//! `(site, kind)` within [`INTERVAL`] by how long its own `internal` took.

use std::collections::HashMap;
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// At most one line per `(site, kind)` this often.
pub const INTERVAL: Duration = Duration::from_secs(60);

/// Lines waiting for the logger thread; more are counted as suppressed.
pub const QUEUE_LEN: usize = 256;

/// What the operator log may say about one failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cause {
    /// A fixed name (`store_corrupt_row`, `store_schema`, `other`, …).
    pub kind: &'static str,
    /// The error's own text, only when it is fixed text with no name in
    /// it; `None` otherwise.
    pub text: Option<String>,
}

impl Cause {
    /// A cause with no more than its kind.
    pub fn kind(kind: &'static str) -> Self {
        Cause { kind, text: None }
    }
}

/// One operator line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    /// Where the mapping to `internal` is (fixed).
    pub site: &'static str,
    /// [`Cause::kind`].
    pub kind: &'static str,
    /// [`Cause::text`].
    pub text: Option<String>,
    /// Lines of this `(site, kind)` not logged since the last one.
    pub suppressed: u64,
}

/// Where the lines go: the daemon installs its log
/// (`lanternfish-daemon` `log::event`); without one they go to stderr.
pub type Sink = Box<dyn Fn(&Line) + Send + Sync>;

static SINK: OnceLock<Sink> = OnceLock::new();

/// Install the sink, once per process (later calls are ignored).
pub fn set_sink(s: Sink) {
    let _ = SINK.set(s);
    // Start the logger thread now, at startup, so the first `internal`
    // answer never pays for the spawn (nor waits on another caller's).
    queue();
}

/// Whether the logger thread has been started.
pub fn is_started() -> bool {
    QUEUE.get().is_some()
}

#[derive(Default)]
struct Bound {
    /// `(site, kind)` -> (last line, suppressed since).
    seen: HashMap<(&'static str, &'static str), (Instant, u64)>,
}

fn bound() -> &'static Mutex<Bound> {
    static B: OnceLock<Mutex<Bound>> = OnceLock::new();
    B.get_or_init(|| Mutex::new(Bound::default()))
}

/// The line to log now for `(site, cause)`, or `None` when the bound
/// suppresses it.
fn admit(site: &'static str, cause: Cause, now: Instant) -> Option<Line> {
    let mut b = bound().lock().unwrap_or_else(|e| e.into_inner());
    let e = b.seen.entry((site, cause.kind));
    use std::collections::hash_map::Entry;
    let suppressed = match e {
        Entry::Vacant(v) => {
            v.insert((now, 0));
            0
        }
        Entry::Occupied(mut o) => {
            let (last, n) = o.get_mut();
            if now.duration_since(*last) < INTERVAL {
                *n += 1;
                return None;
            }
            let s = *n;
            *last = now;
            *n = 0;
            s
        }
    };
    Some(Line {
        site,
        kind: cause.kind,
        text: cause.text,
        suppressed,
    })
}

/// Put back a line the queue refused: it and the ones it stood for count
/// as suppressed at the next admitted line of its `(site, kind)`.
fn requeue(l: &Line) {
    let mut b = bound().lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, n)) = b.seen.get_mut(&(l.site, l.kind)) {
        *n += 1 + l.suppressed;
    }
}

enum Msg {
    Line(Line),
    Flush(SyncSender<()>),
}

/// A bounded queue to a thread that writes each line to `sink`.
struct Queue {
    tx: SyncSender<Msg>,
    /// Whether the thread's loss was reported (once).
    gone_reported: std::sync::atomic::AtomicBool,
}

/// Why [`Queue::offer`] handed a line back.
#[derive(Debug)]
enum Refused {
    /// The queue is full.
    Full(Line),
    /// The logger thread is gone.
    Gone(Line),
}

type SharedSink = Arc<dyn Fn(&Line) + Send + Sync>;

impl Queue {
    fn start(len: usize, sink: SharedSink) -> Queue {
        let (tx, rx) = mpsc::sync_channel::<Msg>(len);
        std::thread::Builder::new()
            .name("lf-oplog".into())
            .spawn(move || {
                for m in rx {
                    match m {
                        // A sink that panics loses its line, never the
                        // thread (which would turn every later line into
                        // a silent `suppressed`).
                        Msg::Line(l) => {
                            let r =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sink(&l)));
                            if r.is_err() {
                                eprintln!(
                                    "lanternfish: the operator-log sink panicked on an \
                                     internal_error line (site={} kind={}); line dropped",
                                    l.site, l.kind
                                );
                            }
                        }
                        Msg::Flush(done) => {
                            let _ = done.send(());
                        }
                    }
                }
            })
            .expect("spawning the operator-log thread");
        Queue {
            tx,
            gone_reported: Default::default(),
        }
    }

    /// Hand `l` over without waiting.
    fn offer(&self, l: Line) -> Result<(), Refused> {
        self.tx.try_send(Msg::Line(l)).map_err(|e| match e {
            TrySendError::Full(Msg::Line(l)) => Refused::Full(l),
            TrySendError::Disconnected(Msg::Line(l)) => Refused::Gone(l),
            _ => unreachable!("only lines are offered"),
        })
    }

    /// Report, once, that the logger thread is gone: lines are then only
    /// counted. `true` the first time.
    fn report_gone(&self) -> bool {
        let first = !self
            .gone_reported
            .swap(true, std::sync::atomic::Ordering::Relaxed);
        if first {
            eprintln!(
                "lanternfish: the operator-log thread is gone; internal_error lines are \
                 counted as suppressed from now on"
            );
        }
        first
    }

    /// Wait until every line handed over before has been written.
    fn flush(&self) {
        let (tx, rx) = mpsc::sync_channel(1);
        if self.tx.send(Msg::Flush(tx)).is_ok() {
            let _ = rx.recv();
        }
    }
}

fn write_line(l: &Line) {
    match SINK.get() {
        Some(s) => s(l),
        None => eprintln!(
            "lanternfish: internal_error site={} kind={}{} suppressed={}",
            l.site,
            l.kind,
            l.text
                .as_deref()
                .map_or(String::new(), |t| format!(" text={t:?}")),
            l.suppressed
        ),
    }
}

static QUEUE: OnceLock<Queue> = OnceLock::new();

fn queue() -> &'static Queue {
    QUEUE.get_or_init(|| Queue::start(QUEUE_LEN, Arc::new(write_line)))
}

/// Log the cause of an `internal` answer at `site` (bounded, never
/// waiting on the sink). The answer is the caller's, unchanged.
pub fn internal_cause(site: &'static str, cause: Cause) {
    deliver(queue(), site, cause, Instant::now());
}

fn deliver(q: &Queue, site: &'static str, cause: Cause, now: Instant) {
    if let Some(l) = admit(site, cause, now) {
        match q.offer(l) {
            Ok(()) => {}
            Err(Refused::Full(l)) => requeue(&l),
            Err(Refused::Gone(l)) => {
                q.report_gone();
                requeue(&l);
            }
        }
    }
}

/// Wait until every line logged before has reached the sink (tests).
/// Lines still queued when the process exits are lost, at most
/// [`QUEUE_LEN`], each a repeat within its key's bound.
pub fn flush() {
    queue().flush();
}

/// [`internal_cause`] with only a kind, and the `internal` error to
/// return: `.map_err(|_| internal_at("deps.resolve", "deps_store"))`.
pub fn internal_at(site: &'static str, kind: &'static str) -> crate::error::ToolError {
    internal_cause(site, Cause::kind(kind));
    crate::error::ToolError::internal()
}

#[cfg(test)]
#[path = "../tests/support/ticks.rs"]
pub(crate) mod ticks;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_line_per_site_and_kind_per_interval() {
        let t0 = Instant::now();
        let site = "test.bound";
        let c = || Cause::kind("k");
        assert_eq!(admit(site, c(), t0).map(|l| l.suppressed), Some(0));
        for i in 1..5 {
            assert!(admit(site, c(), t0 + Duration::from_secs(i)).is_none());
        }
        // Another kind at the same site is its own key.
        assert!(admit(site, Cause::kind("k2"), t0).is_some());
        let l = admit(site, c(), t0 + INTERVAL).unwrap();
        assert_eq!(l.suppressed, 4);
        assert!(admit(site, c(), t0 + INTERVAL).is_none());
    }

    /// The bare `ToolError::internal` mappings allowed per file, by line
    /// and exact count: a cause already logged at its source, or the
    /// server's own values (serialization, a fixed regex), which cannot
    /// fail on stored data. A new mapping written the same way as an
    /// allowed one raises the count and fails.
    const ALLOWED: &[(&str, &str, usize)] = &[
        // The `internal` closure: `note_internal_cause` just above.
        ("core/files.rs", "ToolError::internal()", 1),
        // `Fail::Internal` logs at `From<anyhow::Error>` (core.rs).
        (
            "core/files.rs",
            "Err(Fail::Internal) => return Err(ToolError::internal()),",
            1,
        ),
        // Serializing the server's own values.
        (
            "deps.rs",
            "serde_json::to_value(v).map_err(|_| ToolError::internal())",
            1,
        ),
        ("deps_followup.rs", ".map_err(|_| ToolError::internal())", 1),
        ("claims.rs", ".map_err(|_| ToolError::internal())", 1),
        // Compiling a regex from an escaped path or a constant.
        ("claims.rs", ".map_err(|_| ToolError::internal())?;", 1),
        (
            "claims.rs",
            "let files = Regex::new(BUILD_FILES).map_err(|_| ToolError::internal())?;",
            1,
        ),
        ("claims.rs", ".map_err(|_| ToolError::internal())?", 1),
    ];

    /// The bare mappings of `file`'s non-test `text` beyond [`ALLOWED`].
    fn bare_internal(file: &str, text: &str) -> Vec<String> {
        let body = text.split("#[cfg(test)]\nmod tests").next().unwrap();
        let mut seen: HashMap<&str, usize> = HashMap::new();
        let mut bare = Vec::new();
        for (n, line) in body.lines().enumerate() {
            let t = line.trim();
            if t.starts_with("//") || !t.contains("ToolError::internal") {
                continue;
            }
            let allowed = ALLOWED
                .iter()
                .find(|(f, l, _)| *f == file && *l == t)
                .map_or(0, |a| a.2);
            let c = seen.entry(t).or_default();
            *c += 1;
            if *c > allowed {
                bare.push(format!("{file}:{}: {t}", n + 1));
            }
        }
        bare
    }

    /// R67 L5: every `internal` mapping in the files, revs, deps and
    /// claims code logs its cause first ([`internal_at`]), but the ones
    /// [`ALLOWED`] lists, each at most as often as listed.
    #[test]
    fn every_internal_mapping_in_the_named_files_logs_its_cause() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut bare = Vec::new();
        for f in [
            "core/files.rs",
            "core/revs.rs",
            "deps.rs",
            "deps_followup.rs",
            "claims.rs",
        ] {
            bare.extend(bare_internal(
                f,
                &std::fs::read_to_string(src.join(f)).unwrap(),
            ));
        }
        assert!(
            bare.is_empty(),
            "internal without its cause logged: {bare:#?}"
        );
    }

    /// A second mapping written exactly like an allowed one is caught.
    #[test]
    fn a_duplicate_of_an_allowed_mapping_is_caught() {
        let one = "fn a() {\n    .map_err(|_| ToolError::internal())\n}\n";
        assert!(bare_internal("deps_followup.rs", one).is_empty());
        let two = format!("{one}fn b() {{\n    .map_err(|_| ToolError::internal())\n}}\n");
        assert_eq!(
            bare_internal("deps_followup.rs", &two),
            ["deps_followup.rs:5: .map_err(|_| ToolError::internal())"]
        );
        // Allowed in one file is not allowed in another.
        assert_eq!(bare_internal("core/revs.rs", one).len(), 1);
    }

    /// R67 (design re-read): a sink that panics loses its line, not
    /// the logger thread; later lines still reach the sink.
    #[test]
    fn a_panicking_sink_does_not_stop_the_logger() {
        let seen = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let q = {
            let seen = seen.clone();
            Queue::start(
                8,
                Arc::new(move |l: &Line| {
                    if l.site == "test.panic.first" {
                        panic!("a sink bug");
                    }
                    seen.lock().unwrap().push(l.site);
                }),
            )
        };
        let t0 = Instant::now();
        deliver(&q, "test.panic.first", Cause::kind("k"), t0);
        q.flush();
        deliver(&q, "test.panic.second", Cause::kind("k"), t0);
        q.flush();
        assert_eq!(*seen.lock().unwrap(), ["test.panic.second"]);
        assert!(!q.gone_reported.load(std::sync::atomic::Ordering::Relaxed));
    }

    /// If the thread is gone anyway, that is said once, and the lines are
    /// counted as suppressed.
    #[test]
    fn a_gone_logger_is_reported_once() {
        let (tx, rx) = mpsc::sync_channel::<Msg>(1);
        drop(rx);
        let q = Queue {
            tx,
            gone_reported: Default::default(),
        };
        let t0 = Instant::now();
        deliver(&q, "test.gone", Cause::kind("k"), t0);
        assert!(q.gone_reported.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!q.report_gone(), "once");
        let l = admit("test.gone", Cause::kind("k"), t0 + INTERVAL).unwrap();
        assert_eq!(l.suppressed, 1);
    }

    /// `set_sink` starts the logger thread at startup.
    #[test]
    fn set_sink_starts_the_logger() {
        set_sink(Box::new(|_| {}));
        assert!(is_started());
    }

    /// R67 L5: the admitting path never waits on the sink. With a sink
    /// that blocks, many more lines than the queue holds are all offered
    /// while it is held; the ones the full queue refused are counted as
    /// suppressed in the next line of their `(site, kind)`.
    #[test]
    fn the_admitting_path_never_blocks_on_the_sink() {
        /// Nearly all of these meet a full queue, so a wait there, however
        /// it is bounded, adds up: 0.2 ms a line is past [`LIMIT`], and so
        /// is one wait of two seconds.
        const LINES: usize = 10_000;
        /// Far above what offering the lines takes, and counted as the
        /// machine gives it to this process.
        const LIMIT: Duration = Duration::from_secs(2);
        let gate = Arc::new(Mutex::new(()));
        let held = gate.lock().unwrap();
        let seen = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let q = {
            let (gate, seen) = (gate.clone(), seen.clone());
            Arc::new(Queue::start(
                2,
                Arc::new(move |l: &Line| {
                    drop(gate.lock().unwrap());
                    seen.lock().unwrap().push(l.site);
                }),
            ))
        };
        // Each line has its own site, so that the bound admits them all.
        let sites: Vec<&'static str> = (0..LINES)
            .map(|i| &*format!("test.block.{i}").leak())
            .collect();
        let t0 = Instant::now();
        // The sink stays held until every line has been offered.
        let (offered, all_offered) = mpsc::channel();
        let ticks = super::ticks::Ticks::start();
        {
            let (q, sites) = (q.clone(), sites.clone());
            std::thread::spawn(move || {
                for site in sites {
                    deliver(&q, site, Cause::kind("k"), t0);
                }
                let _ = offered.send(());
            });
        }
        while all_offered.recv_timeout(Duration::from_millis(5)).is_err() {
            assert!(ticks.elapsed() < LIMIT, "admitted lines waited on the sink");
        }
        drop(held);
        q.flush();
        let written: std::collections::HashSet<&str> =
            seen.lock().unwrap().iter().copied().collect();
        // The thread holds one line in the sink and the queue two more;
        // the rest were refused.
        assert!((1..=3).contains(&written.len()), "{written:?}");
        for site in sites.into_iter().filter(|s| !written.contains(s)) {
            let l = admit(site, Cause::kind("k"), t0 + INTERVAL).unwrap();
            assert_eq!(l.suppressed, 1, "{site}");
        }
    }
}
