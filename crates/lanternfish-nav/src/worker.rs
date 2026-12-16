//! The parse worker process (docs/design/nav.md §5).
//!
//! The shipped binaries run [`main`] under a hidden `__nav-worker`
//! subcommand; this crate's test helper `lanternfish-nav-worker` runs it
//! directly. Arguments (appended by the supervisor after the
//! `WorkerCommand`'s own):
//!
//! ```text
//! [__nav-worker] --limits <NavLimits::encode> --memory-bytes <n> --cpu-secs <n> [--test-hook <hook>]
//! ```
//!
//! Before it reads a frame, the worker applies its own limits: it closes
//! every fd >= 3 (fds opened by C code in the parent are not `O_CLOEXEC`),
//! sets `RLIMIT_CPU` and `RLIMIT_AS`, and on Linux sets
//! `PR_SET_NO_NEW_PRIVS`. A failing limit call ends the worker non-zero,
//! which the supervisor treats as a start failure; on macOS a failing
//! `RLIMIT_AS` is logged and ignored (design F20, N-R3). Its environment
//! was cleared by the supervisor (`env_clear`, no passthrough).
//!
//! Test hooks (never set in production; read from the argument list only,
//! since the environment is empty):
//! - `crash-on:<marker>`: SIGKILL itself on a blob containing `marker`;
//! - `abort-on:<marker>`: `abort()` on such a blob;
//! - `hang-on:<marker>`: sleep forever on such a blob;
//! - `garbage-on:<marker>`: answer such a blob with a garbage frame;
//! - `claim-crash-on:<marker>`: answer such a blob with a well-framed
//!   `crash` record (a status only the supervisor may write);
//! - `crash-at-request:<n>`: SIGKILL itself on the n-th request this
//!   process serves (1-based), whatever the content: a failure caused by
//!   the worker's history, not by the blob;
//! - `alloc-on:<marker>`: allocate and touch 4 GiB on such a blob (ends in
//!   an allocation failure under `RLIMIT_AS`);
//! - `dump-env`: after the limits step, write `env <count>` and one
//!   `fd <n>` line per open descriptor to stderr;
//! - `bad-protocol`, `bad-scheme`: send a wrong handshake;
//! - `exit-before-handshake`: exit 3 before the handshake.
// TODO(nav, O15): seccomp on Linux and a sandbox profile on macOS for the
// worker; a cargo-fuzz harness outside the gates.

use std::io::{self, BufReader, BufWriter, Write};

use crate::extract::extract;
use crate::limits::NavLimits;
use crate::protocol::{read_request, write_handshake, write_response};
use crate::scheme::{PROTOCOL, nav_scheme};

/// Parsed worker arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerArgs {
    pub limits: NavLimits,
    pub memory_bytes: u64,
    pub cpu_secs: u64,
    pub test_hook: Option<String>,
}

impl WorkerArgs {
    /// The argument list the supervisor appends.
    pub fn to_args(&self) -> Vec<String> {
        #[cfg_attr(not(feature = "test-seams"), allow(unused_mut))]
        let mut v = vec![
            "--limits".to_string(),
            self.limits.encode(),
            "--memory-bytes".to_string(),
            self.memory_bytes.to_string(),
            "--cpu-secs".to_string(),
            self.cpu_secs.to_string(),
        ];
        // The hook travels only in builds with the test seams.
        #[cfg(feature = "test-seams")]
        if let Some(h) = &self.test_hook {
            v.push("--test-hook".to_string());
            v.push(h.clone());
        }
        v
    }

    /// Parse the arguments after `argv[0]`. A leading `__nav-worker` (the
    /// shipped binaries' subcommand) is skipped.
    pub fn parse(args: &[String]) -> Result<WorkerArgs, String> {
        let mut it = args.iter().peekable();
        if it.peek().is_some_and(|a| *a == "__nav-worker") {
            it.next();
        }
        #[cfg_attr(not(feature = "test-seams"), allow(unused_mut))]
        let (mut limits, mut memory, mut cpu, mut hook) = (None, None, None, None);
        while let Some(flag) = it.next() {
            let value = it.next().ok_or_else(|| format!("{flag}: missing value"))?;
            match flag.as_str() {
                "--limits" => {
                    limits = Some(NavLimits::decode(value).map_err(|e| format!("{e:#}"))?);
                }
                "--memory-bytes" => {
                    memory = Some(value.parse::<u64>().map_err(|e| e.to_string())?);
                }
                "--cpu-secs" => cpu = Some(value.parse::<u64>().map_err(|e| e.to_string())?),
                // Refused as unknown without the test seams.
                #[cfg(feature = "test-seams")]
                "--test-hook" => hook = Some(value.clone()),
                other => return Err(format!("unknown argument {other}")),
            }
        }
        Ok(WorkerArgs {
            limits: limits.ok_or("missing --limits")?,
            memory_bytes: memory.ok_or("missing --memory-bytes")?,
            cpu_secs: cpu.ok_or("missing --cpu-secs")?,
            test_hook: hook,
        })
    }
}

/// The worker entry point: never returns.
pub fn main() -> ! {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(run(&args))
}

/// Exit codes: 0 clean end of input; 2 bad arguments; 3 a limit call
/// failed (or the `exit-before-handshake` hook); 4 an I/O or frame error.
fn run(args: &[String]) -> i32 {
    let args = match WorkerArgs::parse(args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("lanternfish nav worker: {e}");
            return 2;
        }
    };
    if let Err(e) = apply_limits(args.memory_bytes, args.cpu_secs) {
        eprintln!("lanternfish nav worker: {e}");
        return 3;
    }
    #[cfg(feature = "test-seams")]
    let hook = Hook::parse(args.test_hook.as_deref());
    #[cfg(not(feature = "test-seams"))]
    let hook = Hook::None;
    if matches!(hook, Hook::DumpEnv) {
        dump_env();
    }
    if matches!(hook, Hook::ExitBeforeHandshake) {
        return 3;
    }
    let mut scheme = nav_scheme(&args.limits);
    let mut protocol = PROTOCOL;
    match hook {
        Hook::BadProtocol => protocol += 1,
        Hook::BadScheme => scheme[0] ^= 0xff,
        _ => {}
    }
    let mut out = BufWriter::new(io::stdout().lock());
    let mut input = BufReader::new(io::stdin().lock());
    if write_handshake(&mut out, protocol, &scheme).is_err() {
        return 4;
    }
    let mut served = 0u64;
    loop {
        let req = match read_request(&mut input) {
            Ok(Some(r)) => r,
            Ok(None) => return 0,
            Err(_) => return 4,
        };
        served += 1;
        if let Some(action) = hook.action_for(&req.content, served) {
            match action {
                Action::Crash => kill_self(),
                Action::Abort => std::process::abort(),
                Action::Hang => loop {
                    std::thread::sleep(std::time::Duration::from_secs(3600));
                },
                Action::Garbage => {
                    // A header claiming a record far over the frame cap.
                    let _ = out.write_all(&[0xff; 20]);
                    let _ = out.flush();
                    continue;
                }
                Action::ClaimCrash => {
                    let rec = crate::record::NavRecord::failed(crate::record::Status::Crash);
                    if write_response(&mut out, req.seq, 0, &rec.encode()).is_err() {
                        return 4;
                    }
                    continue;
                }
                Action::Alloc => {
                    let v = vec![1u8; 4 << 30];
                    std::hint::black_box(&v);
                }
            }
        }
        let ex = extract(req.grammar, &req.content, &args.limits);
        if write_response(&mut out, req.seq, ex.parse_callbacks, &ex.record.encode()).is_err() {
            return 4;
        }
    }
}

#[derive(Debug)]
#[cfg_attr(not(feature = "test-seams"), allow(dead_code))]
enum Hook {
    None,
    On(Action, Vec<u8>),
    CrashAtRequest(u64),
    DumpEnv,
    BadProtocol,
    BadScheme,
    ExitBeforeHandshake,
}

#[derive(Debug, Clone, Copy)]
#[cfg_attr(not(feature = "test-seams"), allow(dead_code))]
enum Action {
    Crash,
    Abort,
    Hang,
    Garbage,
    ClaimCrash,
    Alloc,
}

impl Hook {
    #[cfg(feature = "test-seams")]
    fn parse(s: Option<&str>) -> Hook {
        let Some(s) = s else { return Hook::None };
        let on = |a, m: &str| Hook::On(a, m.as_bytes().to_vec());
        match s.split_once(':') {
            Some(("crash-on", m)) => on(Action::Crash, m),
            Some(("abort-on", m)) => on(Action::Abort, m),
            Some(("hang-on", m)) => on(Action::Hang, m),
            Some(("garbage-on", m)) => on(Action::Garbage, m),
            Some(("alloc-on", m)) => on(Action::Alloc, m),
            Some(("claim-crash-on", m)) => on(Action::ClaimCrash, m),
            Some(("crash-at-request", n)) => n.parse().map_or(Hook::None, Hook::CrashAtRequest),
            _ => match s {
                "dump-env" => Hook::DumpEnv,
                "bad-protocol" => Hook::BadProtocol,
                "bad-scheme" => Hook::BadScheme,
                "exit-before-handshake" => Hook::ExitBeforeHandshake,
                _ => Hook::None,
            },
        }
    }

    fn action_for(&self, content: &[u8], served: u64) -> Option<Action> {
        match self {
            Hook::CrashAtRequest(n) if *n == served => Some(Action::Crash),
            Hook::On(a, m) if !m.is_empty() && content.windows(m.len()).any(|w| w == m) => Some(*a),
            _ => None,
        }
    }
}

fn kill_self() -> ! {
    // SAFETY: kill(2) on our own pid with SIGKILL; no memory is touched
    // (the `update.rs` test_fault precedent).
    #[allow(unsafe_code)]
    unsafe {
        libc::kill(libc::getpid(), libc::SIGKILL);
    }
    std::thread::sleep(std::time::Duration::from_secs(5));
    std::process::abort()
}

/// The open descriptors of this process, probed with `fcntl(F_GETFD)` from
/// 0 up to the descriptor table size (capped at 2^20). Listing `/dev/fd`
/// or `/proc/self/fd` would open a descriptor and pollute the answer.
pub fn open_fds() -> Vec<i32> {
    let mut v = Vec::new();
    for fd in 0..fd_table_size() {
        // SAFETY: fcntl(F_GETFD) only queries the descriptor flags.
        #[allow(unsafe_code)]
        let r = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if r != -1 {
            v.push(fd);
        }
    }
    v
}

fn fd_table_size() -> i32 {
    // SAFETY: getdtablesize(2) has no arguments and touches no memory.
    #[allow(unsafe_code)]
    let n = unsafe { libc::getdtablesize() };
    n.clamp(3, 1 << 20)
}

fn dump_env() {
    let mut s = format!("env {}\n", std::env::vars_os().count());
    for fd in open_fds() {
        s.push_str(&format!("fd {fd}\n"));
    }
    let _ = io::stderr().write_all(s.as_bytes());
}

/// The worker's self-applied limits (design §5), in one place.
#[allow(unsafe_code)]
fn apply_limits(memory_bytes: u64, cpu_secs: u64) -> Result<(), String> {
    close_fds_from_3();
    // RLIMIT_CPU: soft at `cpu_secs` (SIGXCPU), hard a little above
    // (SIGKILL). A last-resort ceiling: the per-blob limit is the
    // supervisor's wall-clock backstop, and workers are recycled.
    if cpu_secs > 0 {
        set_rlimit(libc::RLIMIT_CPU, cpu_secs, cpu_secs.saturating_add(5))
            .map_err(|e| format!("setrlimit(RLIMIT_CPU): {e}"))?;
    }
    if memory_bytes > 0
        && let Err(e) = set_rlimit(libc::RLIMIT_AS, memory_bytes, memory_bytes)
    {
        if cfg!(target_os = "macos") {
            // macOS does not reliably enforce RLIMIT_AS (F20, N-R3).
            eprintln!("lanternfish nav worker: setrlimit(RLIMIT_AS) ignored on macOS: {e}");
        } else {
            return Err(format!("setrlimit(RLIMIT_AS): {e}"));
        }
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) takes no pointers.
        let r = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
        if r != 0 {
            return Err(format!(
                "prctl(PR_SET_NO_NEW_PRIVS): {}",
                io::Error::last_os_error()
            ));
        }
    }
    Ok(())
}

/// Set a resource limit, never raising the hard limit above its current
/// value (an unprivileged process cannot).
#[allow(unsafe_code)]
fn set_rlimit(resource: RlimitResource, soft: u64, hard: u64) -> io::Result<()> {
    let mut cur = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes one `rlimit` into the struct we own.
    if unsafe { libc::getrlimit(resource, &mut cur) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // `rlim_t` is `u64` on the supported targets (Linux, macOS).
    #[allow(clippy::unnecessary_cast)]
    let max = cur.rlim_max as u64;
    let hard = hard.min(max);
    let new = libc::rlimit {
        rlim_cur: soft.min(hard) as libc::rlim_t,
        rlim_max: hard as libc::rlim_t,
    };
    // SAFETY: setrlimit reads one `rlimit` from a struct we own.
    if unsafe { libc::setrlimit(resource, &new) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
type RlimitResource = libc::__rlimit_resource_t;
#[cfg(not(target_os = "linux"))]
type RlimitResource = libc::c_int;

/// Close every descriptor >= 3. Linux: `close_range(3, ~0)`, falling back
/// to the `/proc/self/fd` list, then to the table-size loop. Elsewhere:
/// the table-size loop.
#[allow(unsafe_code)]
fn close_fds_from_3() {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: close_range takes no pointers; it only closes descriptors.
        let r = unsafe { libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 0u32) };
        if r == 0 {
            return;
        }
        if let Ok(dir) = std::fs::read_dir("/proc/self/fd") {
            let fds: Vec<i32> = dir
                .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
                .filter(|&fd| fd >= 3)
                .collect();
            for fd in fds {
                // SAFETY: closing a descriptor number; EBADF (the listing's
                // own, already closed) is harmless.
                unsafe { libc::close(fd) };
            }
            return;
        }
    }
    for fd in 3..fd_table_size() {
        // SAFETY: closing a descriptor number; EBADF is harmless.
        unsafe { libc::close(fd) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_round_trip() {
        let a = WorkerArgs {
            limits: NavLimits::default(),
            memory_bytes: 1 << 30,
            cpu_secs: 20_060,
            test_hook: Some("crash-on:X".into()),
        };
        assert_eq!(WorkerArgs::parse(&a.to_args()).unwrap(), a);
        let mut with_sub = vec!["__nav-worker".to_string()];
        with_sub.extend(a.to_args());
        assert_eq!(WorkerArgs::parse(&with_sub).unwrap(), a);
        assert!(WorkerArgs::parse(&["--bogus".into(), "1".into()]).is_err());
        assert!(WorkerArgs::parse(&[]).is_err());
    }

    #[test]
    fn hooks_parse() {
        assert!(
            Hook::parse(Some("crash-on:LF_CRASH"))
                .action_for(b"a LF_CRASH b", 1)
                .is_some()
        );
        assert!(
            Hook::parse(Some("crash-on:LF_CRASH"))
                .action_for(b"a b", 1)
                .is_none()
        );
        assert!(Hook::parse(Some("crash-on:")).action_for(b"x", 1).is_none());
        let h = Hook::parse(Some("crash-at-request:2"));
        assert!(h.action_for(b"x", 1).is_none() && h.action_for(b"x", 2).is_some());
        assert!(matches!(Hook::parse(Some("dump-env")), Hook::DumpEnv));
        assert!(matches!(Hook::parse(None), Hook::None));
    }
}
