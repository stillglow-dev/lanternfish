//! Supervisor and worker-pool tests (docs/design/nav.md §9.2), against the
//! real worker process (`lanternfish-nav-worker`) with test hooks passed as
//! arguments.

use std::io::Read;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use lanternfish_nav::{
    Grammar, InfraKind, NavLimits, NavRecord, ParseBackend, ParseItem, Status, WorkerCommand,
    WorkerConfig, parse_all, probe,
};

fn config(hook: Option<&str>) -> WorkerConfig {
    let mut c = WorkerConfig::new(WorkerCommand {
        program: PathBuf::from(env!("CARGO_BIN_EXE_lanternfish-nav-worker")),
        args: Vec::new(),
    });
    c.workers = 1;
    c.backstop = Duration::from_secs(20);
    c.test_hook = hook.map(str::to_string);
    c
}

fn items(contents: &[Vec<u8>]) -> Vec<ParseItem<'_>> {
    contents
        .iter()
        .map(|c| ParseItem {
            grammar: Grammar::Rust,
            content: c,
        })
        .collect()
}

fn src(i: usize, marker: &str) -> Vec<u8> {
    format!("// {marker}\nfn f{i}() {{}}\nconst C{i}: u8 = {i};\n").into_bytes()
}

fn in_process(contents: &[Vec<u8>]) -> Vec<NavRecord> {
    parse_all(
        &ParseBackend::InProcess,
        &NavLimits::default(),
        &items(contents),
    )
    .unwrap()
    .records
}

#[test]
fn crash_is_retried_alone_then_recorded() {
    let contents = vec![src(0, ""), src(1, "LF_CRASH"), src(2, "")];
    let cfg = config(Some("crash-on:LF_CRASH"));
    let out = parse_all(
        &ParseBackend::Worker(cfg),
        &NavLimits::default(),
        &items(&contents),
    )
    .unwrap();
    let want = in_process(&contents);
    assert_eq!(out.records[0], want[0]);
    assert_eq!(out.records[1], NavRecord::failed(Status::Crash));
    assert_eq!(out.records[2], want[2]);
    assert_eq!(out.stats.retries, 1);
    // first worker, the fresh retry worker (killed after its crash), and a
    // new worker for the third item
    assert_eq!(out.stats.worker_spawns, 3);
    assert_eq!(out.stats.by_status.get("crash"), Some(&1));
    assert!(!out.stats.crash_storm);
}

/// A failure caused by the worker's history (here: whatever its 2nd
/// request is) is not blamed on the blob: the retry alone in a fresh
/// worker parses it, so the record is the blob's own.
#[test]
fn retry_alone_clears_a_history_caused_failure() {
    let contents = vec![src(0, ""), src(1, ""), src(2, "")];
    let cfg = config(Some("crash-at-request:2"));
    let out = parse_all(
        &ParseBackend::Worker(cfg),
        &NavLimits::default(),
        &items(&contents),
    )
    .unwrap();
    assert_eq!(out.records, in_process(&contents));
    // Items 1 and 2 are each some worker's 2nd request: both fail once and
    // both parse alone in a fresh worker.
    assert_eq!(out.stats.retries, 2);
    assert_eq!(out.stats.by_status.get("crash"), None);
}

#[test]
fn hang_is_killed_at_the_backstop_and_recorded_timeout() {
    let contents = vec![src(0, "LF_HANG"), src(1, "")];
    let mut cfg = config(Some("hang-on:LF_HANG"));
    cfg.backstop = Duration::from_millis(400);
    let t = Instant::now();
    let out = parse_all(
        &ParseBackend::Worker(cfg),
        &NavLimits::default(),
        &items(&contents),
    )
    .unwrap();
    assert!(t.elapsed() >= Duration::from_millis(800), "two backstops");
    assert_eq!(
        out.records[0],
        NavRecord::failed(Status::Timeout { backstop_ms: 400 })
    );
    assert_eq!(out.records[1], in_process(&contents)[1]);
    assert_eq!(out.stats.by_status.get("timeout"), Some(&1));
}

#[test]
fn abort_counts_as_a_crash() {
    let contents = vec![src(0, "LF_ABORT")];
    let out = parse_all(
        &ParseBackend::Worker(config(Some("abort-on:LF_ABORT"))),
        &NavLimits::default(),
        &items(&contents),
    )
    .unwrap();
    assert_eq!(out.records[0], NavRecord::failed(Status::Crash));
}

#[test]
fn garbage_frame_kills_the_worker() {
    let contents = vec![src(0, ""), src(1, "LF_GARBAGE"), src(2, "")];
    let out = parse_all(
        &ParseBackend::Worker(config(Some("garbage-on:LF_GARBAGE"))),
        &NavLimits::default(),
        &items(&contents),
    )
    .unwrap();
    let want = in_process(&contents);
    assert_eq!(out.records[0], want[0]);
    assert_eq!(out.records[1], NavRecord::failed(Status::Crash));
    assert_eq!(out.records[2], want[2]);
    assert_eq!(
        out.stats.worker_spawns, 3,
        "the garbage worker was replaced"
    );
}

/// A well-framed record with a status only the supervisor may write is
/// malformed too: a worker cannot label its own blob `crash` or `timeout`.
#[test]
fn worker_cannot_claim_a_supervisor_status() {
    let contents = vec![src(0, "LF_CLAIM"), src(1, "")];
    let out = parse_all(
        &ParseBackend::Worker(config(Some("claim-crash-on:LF_CLAIM"))),
        &NavLimits::default(),
        &items(&contents),
    )
    .unwrap();
    assert_eq!(out.records[0], NavRecord::failed(Status::Crash));
    assert_eq!(out.stats.retries, 1, "treated as malformed and retried");
    assert_eq!(out.records[1], in_process(&contents)[1]);
}

#[test]
fn workers_are_recycled_after_their_quota() {
    let contents: Vec<Vec<u8>> = (0..10).map(|i| src(i, "")).collect();
    let mut cfg = config(None);
    cfg.recycle_after = 3;
    let out = parse_all(
        &ParseBackend::Worker(cfg),
        &NavLimits::default(),
        &items(&contents),
    )
    .unwrap();
    assert_eq!(out.records, in_process(&contents));
    assert_eq!(out.stats.recycled, 3);
    assert_eq!(out.stats.worker_spawns, 4);
}

/// No count of failures changes output (review amendment A1): 100 crashing
/// blobs give 100 crash records, every other record is unchanged, and only
/// the warning is raised.
#[test]
fn hundred_crashes_give_hundred_records_and_only_a_warning() {
    let mut contents = Vec::new();
    for i in 0..140 {
        contents.push(src(i, if i % 7 < 5 { "LF_CRASH" } else { "" }));
    }
    let crashing = contents
        .iter()
        .filter(|c| c.windows(8).any(|w| w == b"LF_CRASH"))
        .count();
    assert_eq!(crashing, 100);
    let mut cfg = config(Some("crash-on:LF_CRASH"));
    cfg.workers = 4;
    let out = parse_all(
        &ParseBackend::Worker(cfg),
        &NavLimits::default(),
        &items(&contents),
    )
    .unwrap();
    let want = in_process(&contents);
    for (i, (got, want)) in out.records.iter().zip(&want).enumerate() {
        if i % 7 < 5 {
            assert_eq!(*got, NavRecord::failed(Status::Crash), "item {i}");
        } else {
            assert_eq!(got, want, "item {i}");
        }
    }
    assert_eq!(out.stats.by_status.get("crash"), Some(&100));
    assert!(out.stats.crash_storm, "warning raised past 64");
    // Below the warning level the records are the same and no warning.
    let few: Vec<Vec<u8>> = contents[..14].to_vec();
    let mut cfg = config(Some("crash-on:LF_CRASH"));
    cfg.crash_storm_warn = 64;
    let out_few = parse_all(
        &ParseBackend::Worker(cfg),
        &NavLimits::default(),
        &items(&few),
    )
    .unwrap();
    assert_eq!(out_few.records[..], out.records[..14]);
    assert!(!out_few.stats.crash_storm);
}

#[test]
fn handshake_mismatch_is_an_infrastructure_failure() {
    let contents = vec![src(0, "")];
    for hook in ["bad-protocol", "bad-scheme"] {
        let err = parse_all(
            &ParseBackend::Worker(config(Some(hook))),
            &NavLimits::default(),
            &items(&contents),
        )
        .unwrap_err();
        assert_eq!(err.kind, InfraKind::Handshake, "{hook}: {err}");
    }
    let err = parse_all(
        &ParseBackend::Worker(config(Some("exit-before-handshake"))),
        &NavLimits::default(),
        &items(&contents),
    )
    .unwrap_err();
    assert_eq!(err.kind, InfraKind::NoHandshake, "{err}");
}

#[test]
fn spawn_failure_is_an_infrastructure_failure() {
    let mut cfg = config(None);
    cfg.command.program = PathBuf::from("/nonexistent/lanternfish-nav-worker");
    let contents = vec![src(0, "")];
    let err = parse_all(
        &ParseBackend::Worker(cfg),
        &NavLimits::default(),
        &items(&contents),
    )
    .unwrap_err();
    assert_eq!(err.kind, InfraKind::Spawn, "{err}");
}

/// The eager start (design §18.5): `probe` starts the whole pool with no
/// item at all and reports exactly the infrastructure failures a parse
/// would, so a caller can fail before it knows whether anything needs a
/// parse. In process it is a no-op.
#[test]
fn probe_starts_the_pool_without_items() {
    let mut cfg = config(None);
    cfg.workers = 3;
    probe(&ParseBackend::Worker(cfg.clone()), &NavLimits::default()).unwrap();
    probe(&ParseBackend::InProcess, &NavLimits::default()).unwrap();
    let mut broken = cfg.clone();
    broken.command.program = PathBuf::from("/nonexistent/lanternfish-nav-worker");
    let err = probe(&ParseBackend::Worker(broken), &NavLimits::default()).unwrap_err();
    assert_eq!(err.kind, InfraKind::Spawn, "{err}");
    for (hook, kind) in [
        ("bad-scheme", InfraKind::Handshake),
        ("exit-before-handshake", InfraKind::NoHandshake),
    ] {
        let err = probe(
            &ParseBackend::Worker(config(Some(hook))),
            &NavLimits::default(),
        )
        .unwrap_err();
        assert_eq!(err.kind, kind, "{hook}: {err}");
    }
}

/// A fresh worker that dies before its handshake during the retry is an
/// infrastructure failure, not a per-blob status. The program is a shell
/// wrapper that runs the real worker once and exits 3 on every later
/// start (its state lives in a marker file, as the environment is empty).
#[test]
fn retry_worker_dying_before_handshake_is_an_infrastructure_failure() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("lanternfish-nav-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let marker = dir.join("started-once");
    let _ = std::fs::remove_file(&marker);
    let script = dir.join("worker.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nif [ -e '{m}' ]; then exit 3; fi\n: > '{m}'\nexec '{w}' \"$@\"\n",
            m = marker.display(),
            w = env!("CARGO_BIN_EXE_lanternfish-nav-worker"),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = config(Some("crash-on:LF_CRASH"));
    cfg.command.program = script;
    let contents = vec![src(0, ""), src(1, "LF_CRASH")];
    let err = parse_all(
        &ParseBackend::Worker(cfg),
        &NavLimits::default(),
        &items(&contents),
    )
    .unwrap_err();
    assert_eq!(err.kind, InfraKind::NoHandshake, "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Blobs over the file limit are `too_large` without a worker (none is
/// spawned, so a broken worker program does not matter).
#[test]
fn over_file_limit_needs_no_worker() {
    let limits = NavLimits {
        max_file_bytes: 4,
        ..NavLimits::default()
    };
    let mut cfg = config(None);
    cfg.command.program = PathBuf::from("/nonexistent/lanternfish-nav-worker");
    let contents = vec![b"0123456789".to_vec()];
    let out = parse_all(&ParseBackend::Worker(cfg), &limits, &items(&contents)).unwrap();
    assert_eq!(out.records[0], NavRecord::failed(Status::TooLarge));
    assert_eq!(out.stats.worker_spawns, 0);
}

/// The worker's environment is empty and its only open descriptors are
/// 0-2, although the parent holds an extra descriptor without CLOEXEC.
#[test]
fn worker_env_is_empty_and_only_fds_0_to_2_are_open() {
    // SAFETY: dup(2) of our own stderr; the copy has no CLOEXEC flag.
    #[allow(unsafe_code)]
    let extra = unsafe { libc::dup(2) };
    assert!(extra >= 3);
    // SAFETY: reading the flags of a descriptor we own.
    #[allow(unsafe_code)]
    let flags = unsafe { libc::fcntl(extra, libc::F_GETFD) };
    assert_eq!(flags & libc::FD_CLOEXEC, 0, "the extra fd is inheritable");
    let cfg = config(Some("dump-env"));
    let dir = std::env::temp_dir();
    let mut child = cfg
        .spawn_command(&NavLimits::default(), &dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    child.wait().unwrap();
    // SAFETY: closing the descriptor we dup'ed.
    #[allow(unsafe_code)]
    unsafe {
        libc::close(extra)
    };
    let lines: Vec<&str> = err
        .lines()
        .filter(|l| l.starts_with("env ") || l.starts_with("fd "))
        .collect();
    assert_eq!(lines, ["env 0", "fd 0", "fd 1", "fd 2"], "stderr: {err}");
}

/// On Linux `RLIMIT_AS` bounds the worker: an allocation over it ends the
/// worker, and the blob is recorded `crash`. (Not run on macOS, F20.)
#[cfg(target_os = "linux")]
#[test]
fn rlimit_as_turns_a_huge_allocation_into_a_crash() {
    let contents = vec![src(0, "LF_ALLOC"), src(1, "")];
    let mut cfg = config(Some("alloc-on:LF_ALLOC"));
    cfg.memory_bytes = 512 << 20;
    let out = parse_all(
        &ParseBackend::Worker(cfg),
        &NavLimits::default(),
        &items(&contents),
    )
    .unwrap();
    assert_eq!(out.records[0], NavRecord::failed(Status::Crash));
    assert_eq!(out.records[1], in_process(&contents)[1]);
}
