//! Git child processes with bounds.
//!
//! What git costs is set by the repository, which is untrusted, and the size
//! of an object does not say what reading it takes: trees share subtrees, and
//! a file can be stored as a difference from a larger one. So every git
//! process that reads a mirror gets a memory limit and a deadline here, and its reader a byte bound. A
//! child stopped by one of them is [`Error::GitLimit`], which a caller
//! reports as an incomplete answer: never as an empty one.
//!
//! **Memory** is `RLIMIT_DATA` on Linux (4.7 or later), which counts what
//! git allocates and not the pack files it maps for reading. `RLIMIT_AS`
//! would count both, so a repository with large packs would fail for its
//! size alone. It is set with `prlimit` just after the spawn: `Command`
//! keeps its cheap spawn path, and git cannot allocate much in between.
//! Other systems have no such limit for another process; there the deadline
//! and the byte bounds hold alone.
//!
//! Git processes that write (fetch, commit-graph, ref updates) are not
//! started here: stopping one in the middle has a cost of its own.

use std::ffi::OsStr;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant};

use crate::error::{Error, Result};

/// Bytes of a child's stderr kept.
const STDERR_KEEP: usize = 4096;
/// How often the watch of a child without a running deadline looks.
const WATCH_TICK: Duration = Duration::from_millis(500);

/// Bounds of one git child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChildLimits {
    /// Bytes of memory it may allocate (Linux only; see the module docs).
    pub memory: u64,
    /// How long it may run; for a long-lived reader, how long one read may
    /// take.
    pub time: Duration,
}

impl ChildLimits {
    /// For a request. Git needs about 400 bytes per changed path, so 1 GiB
    /// is more than the diff of a million paths needs; a file that can be
    /// served is at most 16 MiB, and git stores one against a base of at
    /// most 32 times its size. The time is less than a batch call has.
    pub const REQUEST: ChildLimits = ChildLimits {
        memory: 1 << 30,
        time: Duration::from_secs(60),
    };
    /// For the indexer, which runs few at a time and should rather wait
    /// than leave a large repository out: 2 GiB holds the largest object
    /// git stores as a difference (`core.bigFileThreshold`, 512 MiB) with
    /// its base and the cache beside it.
    pub const INDEX: ChildLimits = ChildLimits {
        memory: 2 << 30,
        time: Duration::from_secs(600),
    };
}

/// Which bound stopped a git child.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LimitKind {
    /// It could not allocate more memory.
    Memory,
    /// It ran past its time.
    Time,
    /// It wrote more than its reader takes.
    Output,
    /// Its answers add up to more than the reader takes
    /// ([`super::size::measure`]).
    Size,
    /// All that was read of one repository took too long together.
    BuildTime,
}

impl LimitKind {
    /// The bound, in words.
    pub fn as_str(self) -> &'static str {
        match self {
            LimitKind::Memory => "memory",
            LimitKind::Time => "time",
            LimitKind::Output => "output",
            LimitKind::Size => "size",
            LimitKind::BuildTime => "build time",
        }
    }
}

/// Whether git's stderr says that an allocation failed. The text can hold
/// names from the repository, so it decides only how the failure of this
/// repository's own read is reported.
pub(crate) fn says_out_of_memory(stderr: &[u8]) -> bool {
    let t = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    t.contains("out of memory") || t.contains("cannot allocate memory")
}

/// Limit the memory `child` may allocate from now on; a lower limit it has
/// already stays. No effect outside Linux, or on a child that has already
/// ended.
pub fn limit_memory(child: &Child, bytes: u64) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let pid = child.id() as libc::pid_t;
        let bytes = bytes as libc::rlim_t;
        let mut old = libc::rlimit {
            rlim_cur: bytes,
            rlim_max: bytes,
        };
        // SAFETY: prlimit writes one `rlimit` to a struct we own, and reads
        // none (a null new limit). The child is not reaped before its
        // `Child` is waited for, so the pid is still its own.
        #[allow(unsafe_code)]
        let mut r = unsafe { libc::prlimit(pid, libc::RLIMIT_DATA, std::ptr::null(), &mut old) };
        if r == 0 {
            // A hard limit cannot be raised without privileges.
            let new = libc::rlimit {
                rlim_cur: bytes.min(old.rlim_cur),
                rlim_max: bytes.min(old.rlim_max),
            };
            // SAFETY: as above, with the structs' parts swapped.
            #[allow(unsafe_code)]
            {
                r = unsafe { libc::prlimit(pid, libc::RLIMIT_DATA, &new, std::ptr::null_mut()) };
            }
        }
        if r != 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::ESRCH) {
                return Err(e);
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (child, bytes);
    Ok(())
}

/// Whether the kernel ended the child for memory: nothing here sends this
/// signal but a deadline or [`GitChild::kill`], and those are looked at
/// first. Under a container's limit the kernel sends it.
fn killed(st: ExitStatus) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::process::ExitStatusExt::signal(&st) == Some(libc::SIGKILL)
    }
    #[cfg(not(unix))]
    {
        let _ = st;
        false
    }
}

/// The state the watch thread shares with its [`GitChild`].
#[derive(Debug)]
struct Watched {
    child: Mutex<Child>,
    start: Instant,
    /// Milliseconds after `start` when the child is killed; 0: not now.
    until: AtomicU64,
    timed_out: AtomicBool,
}

impl Watched {
    fn child(&self) -> MutexGuard<'_, Child> {
        self.child.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn arm(&self, time: Duration) {
        let at = self.start.elapsed().saturating_add(time).as_millis();
        self.until.store(
            u64::try_from(at).unwrap_or(u64::MAX).max(1),
            Ordering::SeqCst,
        );
    }

    /// Time left, `None` when no deadline runs.
    fn left(&self) -> Option<Duration> {
        match self.until.load(Ordering::SeqCst) {
            0 => None,
            at => Some(Duration::from_millis(at).saturating_sub(self.start.elapsed())),
        }
    }
}

/// A running git child: limited memory, a deadline that kills it whatever
/// its reader does, and its stderr read to the end. Dropping it kills and
/// reaps it.
#[derive(Debug)]
pub struct GitChild {
    watched: Arc<Watched>,
    /// Dropped with the child, which ends the watch.
    _end: mpsc::Sender<()>,
    stderr: mpsc::Receiver<Vec<u8>>,
    git_dir: Option<PathBuf>,
}

/// The `--git-dir` of a command of [`super::git_cmd`].
fn git_dir_of(cmd: &Command) -> Option<PathBuf> {
    let mut args = cmd.get_args();
    args.find(|a| *a == OsStr::new("--git-dir"))?;
    args.next().map(PathBuf::from)
}

impl GitChild {
    /// Start `cmd` under `limits`, with its deadline running. The caller
    /// sets stdin and stdout; stderr is taken here.
    pub fn spawn(cmd: &mut Command, limits: ChildLimits) -> Result<GitChild> {
        let git_dir = git_dir_of(cmd);
        let failed = |e: std::io::Error| Error::Git(format!("spawn git: {e}"));
        let mut child = cmd.stderr(Stdio::piped()).spawn().map_err(failed)?;
        if let Err(e) = limit_memory(&child, limits.memory) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::Git(format!("limit the memory of git: {e}")));
        }
        let (etx, stderr) = mpsc::channel();
        if let Some(mut err) = child.stderr.take() {
            std::thread::spawn(move || {
                let mut kept = Vec::new();
                let mut buf = [0u8; 4096];
                while let Ok(n @ 1..) = err.read(&mut buf) {
                    kept.extend_from_slice(&buf[..n.min(STDERR_KEEP - kept.len())]);
                }
                let _ = etx.send(kept);
            });
        }
        let watched = Arc::new(Watched {
            child: Mutex::new(child),
            start: Instant::now(),
            until: AtomicU64::new(0),
            timed_out: AtomicBool::new(false),
        });
        watched.arm(limits.time);
        let (end, ended) = mpsc::channel::<()>();
        let w = Arc::clone(&watched);
        std::thread::spawn(move || {
            loop {
                let wait = match w.left() {
                    Some(Duration::ZERO) => {
                        w.timed_out.store(true, Ordering::SeqCst);
                        let _ = w.child().kill();
                        return;
                    }
                    // A deadline can be replaced by an earlier one.
                    Some(d) => d.min(WATCH_TICK),
                    None => WATCH_TICK,
                };
                if ended.recv_timeout(wait) != Err(mpsc::RecvTimeoutError::Timeout) {
                    return;
                }
            }
        });
        Ok(GitChild {
            watched,
            _end: end,
            stderr,
            git_dir,
        })
    }

    /// Stop the child without ending it: from here on it answers nothing.
    #[cfg(test)]
    #[allow(unsafe_code)]
    pub(super) fn suspend(&self) {
        let pid = self.watched.child().id() as libc::pid_t;
        // SAFETY: a signal to our own child, which is not reaped while its
        // `Child` was not waited for, so the pid is still its own.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
    }

    /// The child's stdin, if piped and not yet taken.
    pub fn take_stdin(&self) -> Option<ChildStdin> {
        self.watched.child().stdin.take()
    }

    /// The child's stdout, if piped and not yet taken.
    pub fn take_stdout(&self) -> Option<ChildStdout> {
        self.watched.child().stdout.take()
    }

    /// Start a new deadline, `time` from now.
    pub(super) fn arm(&self, time: Duration) {
        self.watched.arm(time);
    }

    /// Stop the deadline: the child is idle.
    pub(super) fn disarm(&self) {
        self.watched.until.store(0, Ordering::SeqCst);
    }

    /// Kill and reap the child.
    pub fn kill(&self) {
        let mut c = self.watched.child();
        let _ = c.kill();
        let _ = c.wait();
    }

    /// The error for a child stopped by `kind`.
    pub fn stopped(&self, kind: LimitKind) -> Error {
        Error::GitLimit {
            git_dir: self.git_dir.clone(),
            kind,
        }
    }

    /// `e`, met while reading the child's stdout, or the limit that ended
    /// the child if one did.
    pub fn cause(&self, e: Error) -> Error {
        if self.watched.timed_out.load(Ordering::SeqCst) {
            return self.stopped(LimitKind::Time);
        }
        // A child that ended closes stderr at once; one that lives does not.
        match self.stderr.recv_timeout(Duration::from_millis(100)) {
            Ok(text) if says_out_of_memory(&text) => self.stopped(LimitKind::Memory),
            // Its stderr is closed: it has ended, or is about to.
            Ok(_) => {
                std::thread::sleep(Duration::from_millis(1));
                match self.watched.child().try_wait() {
                    Ok(Some(st)) if killed(st) => self.stopped(LimitKind::Memory),
                    _ => e,
                }
            }
            _ => e,
        }
    }

    /// Wait for the child, whose stdout has been read to its end: its exit
    /// status and the start of its stderr, or [`Error::GitLimit`].
    pub fn finish(self) -> Result<(ExitStatus, Vec<u8>)> {
        let status = loop {
            // Not `wait`: the watch must be able to take the lock and kill.
            if let Some(st) = self.watched.child().try_wait()? {
                break st;
            }
            std::thread::sleep(Duration::from_micros(200));
        };
        let stderr = self
            .stderr
            .recv_timeout(Duration::from_secs(1))
            .unwrap_or_default();
        if status.success() {
            return Ok((status, stderr));
        }
        if self.watched.timed_out.load(Ordering::SeqCst) {
            return Err(self.stopped(LimitKind::Time));
        }
        if says_out_of_memory(&stderr) || killed(status) {
            return Err(self.stopped(LimitKind::Memory));
        }
        Ok((status, stderr))
    }
}

impl Drop for GitChild {
    fn drop(&mut self) {
        self.kill();
    }
}

/// What [`output`] collected.
#[derive(Debug)]
pub struct GitOutput {
    /// The exit status.
    pub status: ExitStatus,
    /// All of stdout.
    pub stdout: Vec<u8>,
    /// The start of stderr.
    pub stderr: Vec<u8>,
}

/// Run `cmd` under `limits` with `input` on its stdin, and collect at most
/// `max_output` bytes of stdout. More, too much memory or too long is
/// [`Error::GitLimit`]; the child is always reaped.
pub fn output(
    cmd: &mut Command,
    input: Option<Vec<u8>>,
    limits: ChildLimits,
    max_output: u64,
) -> Result<GitOutput> {
    cmd.stdout(Stdio::piped()).stdin(if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let child = GitChild::spawn(cmd, limits)?;
    // Not joined: a child that exits early closes the pipe, and its exit
    // status says whether that was an answer.
    if let (Some(data), Some(mut w)) = (input, child.take_stdin()) {
        std::thread::spawn(move || {
            let _ = w.write_all(&data);
        });
    }
    let mut stdout = Vec::new();
    let out = child.take_stdout().expect("piped stdout");
    out.take(max_output.saturating_add(1))
        .read_to_end(&mut stdout)?;
    if stdout.len() as u64 > max_output {
        return Err(child.stopped(LimitKind::Output));
    }
    let (status, stderr) = child.finish()?;
    Ok(GitOutput {
        status,
        stdout,
        stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", script]);
        c
    }

    fn limits(time: Duration) -> ChildLimits {
        ChildLimits {
            memory: 24 << 20,
            time,
        }
    }

    fn kind(r: Result<GitOutput>) -> LimitKind {
        match r {
            Err(Error::GitLimit { kind, .. }) => kind,
            other => panic!("not a limit: {:?}", other.map(|o| o.status)),
        }
    }

    #[test]
    fn a_child_past_its_time_is_killed_even_when_it_keeps_writing() {
        let t = Instant::now();
        let slow = limits(Duration::from_millis(200));
        for script in ["exec sleep 30", "while :; do echo x; sleep 0.05; done"] {
            let r = output(&mut sh(script), None, slow, 1 << 30);
            assert_eq!(kind(r), LimitKind::Time, "{script}");
        }
        assert!(t.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn output_is_taken_up_to_its_bound_and_never_cut_silently() {
        let l = limits(Duration::from_secs(30));
        let ok = output(&mut sh("printf 12345"), None, l, 5).unwrap();
        assert_eq!(ok.stdout, b"12345");
        let over = output(&mut sh("printf 123456"), None, l, 5);
        assert_eq!(kind(over), LimitKind::Output);
    }

    /// A kill that is not ours is the kernel's, for memory.
    #[test]
    fn a_child_killed_from_outside_ran_out_of_memory() {
        let l = limits(Duration::from_secs(30));
        let r = output(&mut sh("kill -9 $$"), None, l, 9);
        assert_eq!(kind(r), LimitKind::Memory);
        let r = output(&mut sh("kill -15 $$"), None, l, 9).unwrap();
        assert_eq!(r.status.code(), None);

        let child = GitChild::spawn(sh("kill -9 $$").stdout(Stdio::piped()), l).unwrap();
        let mut out = Vec::new();
        child.take_stdout().unwrap().read_to_end(&mut out).unwrap();
        match child.cause(Error::Git("cut".into())) {
            Error::GitLimit { kind, .. } => assert_eq!(kind, LimitKind::Memory),
            e => panic!("{e}"),
        }
    }

    /// The lower of two limits holds, and a process that has a lower one is
    /// no failure.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_lower_memory_limit_stays() {
        for (own, limit, want) in [(1000, 5000, 1000), (5000, 1000, 1000)] {
            let mut c = sh(&format!(
                "ulimit -d {own}; echo; read x; ulimit -S -d; ulimit -H -d"
            ));
            c.stdin(Stdio::piped()).stdout(Stdio::piped());
            let mut c = c.spawn().unwrap();
            let mut out = c.stdout.take().unwrap();
            out.read_exact(&mut [0]).unwrap();
            limit_memory(&c, limit << 10).unwrap();
            drop(c.stdin.take());
            let mut got = String::new();
            out.read_to_string(&mut got).unwrap();
            c.wait().unwrap();
            assert_eq!(got, format!("{want}\n{want}\n"));
        }
    }

    #[test]
    fn a_failure_that_is_no_limit_keeps_its_status_and_text() {
        let l = limits(Duration::from_secs(30));
        let o = output(
            &mut sh("cat; echo no >&2; exit 3"),
            Some(b"in".to_vec()),
            l,
            9,
        )
        .unwrap();
        assert_eq!(o.status.code(), Some(3));
        assert_eq!((&o.stdout[..], &o.stderr[..]), (&b"in"[..], &b"no\n"[..]));
    }

    /// The limit is the kernel's: a child that asks for more than it may
    /// have is refused, while one that maps a larger file to read it is not.
    #[cfg(target_os = "linux")]
    #[test]
    fn memory_is_limited_for_what_git_allocates_not_for_what_it_maps() {
        let d = tempfile::tempdir().unwrap();
        let run = |args: &[&str], limits, input: Option<Vec<u8>>| {
            let mut c = super::super::git_cmd(&d.path().join("r.git"));
            output(c.args(args), input, limits, 1 << 30)
        };
        let l = limits(Duration::from_secs(60));
        let text = |o: GitOutput| {
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8(o.stdout).unwrap().trim().to_owned()
        };
        text(run(&["init", "-q", "--bare"], ChildLimits::INDEX, None).unwrap());
        let write = &["hash-object", "-w", "--stdin"];
        // Two like objects of 30 MiB, one packed as a difference from the
        // other: git holds both to give either.
        let pack = d.path().join("r.git/objects/pack/pack");
        let packed = |ids: &[String]| {
            let ids = (ids.join("\n") + "\n").into_bytes();
            let args = &["pack-objects", "-q", pack.to_str().unwrap()];
            text(run(args, ChildLimits::INDEX, Some(ids)).unwrap());
            text(run(&["prune-packed", "-q"], ChildLimits::INDEX, None).unwrap());
        };
        let pair = [0u8, 1].map(|last| {
            let mut b = vec![0u8; 30 << 20];
            b.push(last);
            text(run(write, ChildLimits::INDEX, Some(b)).unwrap())
        });
        packed(&pair);
        let read = |id: &str| run(&["cat-file", "blob", id], l, None);
        let stopped = pair.iter().filter(|id| match read(id) {
            Err(Error::GitLimit { kind, .. }) => kind == LimitKind::Memory,
            _ => false,
        });
        assert!(stopped.count() > 0);

        // A pack of more than the limit, stored without compression, whose
        // small object is read through a map.
        let mut noise = blake3::Hasher::new().finalize_xof();
        let mut objects = Vec::new();
        for _ in 0..3 {
            let mut b = vec![0u8; 10 << 20];
            noise.fill(&mut b);
            objects.push(text(run(write, ChildLimits::INDEX, Some(b)).unwrap()));
        }
        let small = text(run(write, ChildLimits::INDEX, Some(b"small\n".to_vec())).unwrap());
        objects.push(small.clone());
        packed(&objects);
        assert_eq!(text(read(&small).unwrap()), "small");
    }
}
