//! R86: the daemon owns its log file. With `[log] file`, `run` writes its
//! log there, not to the stderr it was started with; SIGHUP reopens the
//! path (after a rotation renamed the file); `[log] pid_file` holds the
//! pid while it runs and is removed on a clean stop. `check-config`
//! refuses a log file others can write, a link, and relative paths.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_lanternfish-daemon")
}

fn chmod(p: &Path, m: u32) {
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
}

fn real_git() -> PathBuf {
    let g = lanternfish_core::git::git_binary();
    assert!(
        g.is_absolute(),
        "these tests need an absolute git: set LANTERNFISH_GIT"
    );
    g
}

/// A private temp dir with `data/` and `log/` (0700), an empty static
/// token list and a serve-only config whose `[log]` table is `log`, with
/// `{D}` standing for the temp dir.
fn world(log: &str) -> (tempfile::TempDir, PathBuf) {
    let d = tempfile::tempdir().unwrap();
    chmod(d.path(), 0o700);
    let data = d.path().join("data");
    std::fs::create_dir(&data).unwrap();
    chmod(&data, 0o700);
    let t = d.path().join("tokens.json");
    std::fs::write(&t, "{\"tokens\":[]}").unwrap();
    chmod(&t, 0o600);
    std::fs::create_dir(d.path().join("log")).unwrap();
    chmod(&d.path().join("log"), 0o700);
    let cfg = d.path().join("lanternfish.toml");
    std::fs::write(
        &cfg,
        format!(
            r#"data_dir = "{data}"
roles = ["serve"]

[log]
{log}

[serve]
listen = "127.0.0.1:0"

[auth]
mode = "static"
static_tokens = "{tokens}"
"#,
            data = data.display(),
            tokens = t.display(),
            log = log.replace("{D}", &d.path().display().to_string()),
        ),
    )
    .unwrap();
    (d, cfg)
}

fn daemon(sub: &str, cfg: &Path) -> Output {
    Command::new(bin())
        .args([sub, "--config"])
        .arg(cfg)
        .env("LANTERNFISH_GIT", real_git())
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn refused(o: &Output, needle: &str) {
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        !o.status.success(),
        "expected a refusal ({needle:?}); stderr: {err}"
    );
    assert!(err.contains(needle), "expected {needle:?} in {err}");
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap_or_default()
}

/// Waits up to 30 s for `p` to contain `needle`.
/// How long a test waits for the daemon to reach a state. It is a bound on
/// a hang, not a measure of speed: the daemon is polled every 25 ms and a
/// dead daemon is reported at once, so only a live but stalled one runs to
/// the deadline. In a full gate (a thousand tests, several of them 40 s or
/// more) a cold daemon start was seen to take longer than 30 s to log
/// `bound` (gate log 0ef648cc-20261214-104614-35222), with the process alive
/// and the log reopened; what the test checks (SIGHUP is not fatal) does
/// not depend on the pace.
const STARTUP_DEADLINE: Duration = Duration::from_secs(180);

fn wait_for(p: &Path, needle: &str, child: &mut Child) -> String {
    let deadline = Instant::now() + STARTUP_DEADLINE;
    loop {
        let s = read(p);
        if s.contains(needle) {
            return s;
        }
        if let Ok(Some(st)) = child.try_wait() {
            panic!(
                "the daemon exited ({st}) before {needle:?} reached {}",
                p.display()
            );
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("{needle:?} never reached {}; it holds: {s}", p.display());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn signal(child: &Child, sig: libc::c_int) {
    // SAFETY: kill(2) on the child this test spawned.
    #[allow(unsafe_code)]
    let r = unsafe { libc::kill(child.id() as libc::pid_t, sig) };
    assert_eq!(r, 0, "kill({sig})");
}

#[test]
fn log_file_is_written_reopened_on_sighup_and_the_pid_file_follows_the_process() {
    let (d, cfg) = world("file = \"{D}/log/daemon.log\"\npid_file = \"{D}/log/daemon.pid\"");
    let log = d.path().join("log/daemon.log");
    let pid = d.path().join("log/daemon.pid");
    let mut child = Command::new(bin())
        .args(["run", "--config"])
        .arg(&cfg)
        .env("LANTERNFISH_GIT", real_git())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // The log goes to the file, not to stderr.
    let first = wait_for(&log, "\"event\":\"bound\"", &mut child);
    assert!(first.lines().all(|l| l.starts_with('{')), "{first}");
    use std::os::unix::fs::MetadataExt;
    assert_eq!(
        std::fs::metadata(&log).unwrap().mode() & 0o077,
        0,
        "log file mode"
    );
    // The pid file names the process.
    assert_eq!(read(&pid).trim(), child.id().to_string());

    // A rotation: the file is renamed, then SIGHUP. The daemon reopens
    // the path; the renamed file gets nothing more.
    let rotated = d.path().join("log/daemon.log.0");
    std::fs::rename(&log, &rotated).unwrap();
    signal(&child, libc::SIGHUP);
    let second = wait_for(&log, "\"event\":\"log_reopened\"", &mut child);
    assert!(!second.contains("sighup_ignored"), "{second}");
    let old = read(&rotated);
    assert!(
        !old.contains("log_reopened"),
        "the renamed file got the reopen line: {old}"
    );
    // Twice, to show the reopen is not one-shot.
    std::fs::rename(&log, d.path().join("log/daemon.log.1")).unwrap();
    signal(&child, libc::SIGHUP);
    wait_for(&log, "\"event\":\"log_reopened\"", &mut child);

    // A clean stop: the shutdown line lands in the current file, and the
    // pid file is gone.
    signal(&child, libc::SIGTERM);
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        assert!(
            Instant::now() < deadline,
            "the daemon did not stop on SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    assert!(status.success(), "{status}");
    assert!(
        read(&log).contains("\"event\":\"shutdown\""),
        "{}",
        read(&log)
    );
    assert!(!pid.exists(), "the pid file outlived a clean stop");
    // Nothing structured went to stderr.
    let mut err = String::new();
    use std::io::Read;
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    assert!(!err.contains("\"event\""), "log lines on stderr: {err}");
}

#[test]
fn check_config_refuses_bad_log_paths() {
    let (_d, cfg) = world("file = \"log/daemon.log\"");
    refused(&daemon("check-config", &cfg), "log.file");
    let (_d, cfg) = world("pid_file = \"daemon.pid\"");
    refused(&daemon("check-config", &cfg), "log.pid_file");
    let (_d, cfg) = world("file = \"{D}/log/x\"\npid_file = \"{D}/log/x\"");
    refused(&daemon("check-config", &cfg), "log.pid_file");

    // An existing log file others can write, and a link.
    let (d, cfg) = world("file = \"{D}/log/daemon.log\"");
    let log = d.path().join("log/daemon.log");
    let o = daemon("check-config", &cfg);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    std::fs::write(&log, "").unwrap();
    chmod(&log, 0o666);
    refused(&daemon("check-config", &cfg), "log.file");
    std::fs::remove_file(&log).unwrap();
    std::os::unix::fs::symlink(d.path().join("elsewhere"), &log).unwrap();
    refused(&daemon("check-config", &cfg), "log.file");
    std::fs::remove_file(&log).unwrap();
    // A missing directory.
    let text = read(&cfg).replace("log/daemon.log", "nope/daemon.log");
    std::fs::write(&cfg, text).unwrap();
    refused(&daemon("check-config", &cfg), "log.file");
}

/// Starts `run` on `cfg` with stderr piped (the "original stderr", where
/// launchd's `StandardErrorPath` would be).
fn spawn_run(cfg: &Path) -> Child {
    Command::new(bin())
        .args(["run", "--config"])
        .arg(cfg)
        .env("LANTERNFISH_GIT", real_git())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn stop(mut child: Child) -> String {
    signal(&child, libc::SIGTERM);
    let deadline = Instant::now() + Duration::from_secs(30);
    while child.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "the daemon did not stop on SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let mut err = String::new();
    use std::io::Read;
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    err
}

/// R86 review M2: a reopen that fails (the rotator left a file others can
/// read at the path) is reported in the old file and on the original
/// stderr; the old file stays in use; a later SIGHUP, once the path is
/// fixed, reopens.
#[test]
fn a_failed_reopen_is_reported_on_the_original_stderr_too() {
    let (d, cfg) = world("file = \"{D}/log/daemon.log\"");
    let log = d.path().join("log/daemon.log");
    let mut child = spawn_run(&cfg);
    wait_for(&log, "\"event\":\"bound\"", &mut child);
    let rotated = d.path().join("log/daemon.log.0");
    std::fs::rename(&log, &rotated).unwrap();
    std::fs::write(&log, "").unwrap();
    chmod(&log, 0o644);
    signal(&child, libc::SIGHUP);
    wait_for(&rotated, "\"event\":\"log_reopen_failed\"", &mut child);
    assert!(read(&log).is_empty(), "the refused file was written to");
    chmod(&log, 0o600);
    signal(&child, libc::SIGHUP);
    wait_for(&log, "\"event\":\"log_reopened\"", &mut child);
    let err = stop(child);
    assert!(
        err.contains("\"event\":\"log_reopen_failed\""),
        "original stderr: {err}"
    );
    assert!(
        !err.contains("\"event\":\"bound\""),
        "ordinary lines on stderr: {err}"
    );
}

/// R86 review L6: SIGHUPs from the moment the log file exists (startup,
/// before the runtime's handler) never end the process; it comes up and
/// a reopen is logged.
#[test]
fn sighup_during_startup_is_not_fatal() {
    let (d, cfg) = world("file = \"{D}/log/daemon.log\"");
    let log = d.path().join("log/daemon.log");
    let mut child = spawn_run(&cfg);
    let deadline = Instant::now() + STARTUP_DEADLINE;
    while !log.exists() {
        assert!(Instant::now() < deadline, "no log file");
        assert!(
            child.try_wait().unwrap().is_none(),
            "exited before the log file"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    for _ in 0..5 {
        signal(&child, libc::SIGHUP);
        std::thread::sleep(Duration::from_millis(2));
    }
    wait_for(&log, "\"event\":\"bound\"", &mut child);
    wait_for(&log, "\"event\":\"log_reopened\"", &mut child);
    assert!(
        child.try_wait().unwrap().is_none(),
        "SIGHUP ended the process"
    );
    stop(child);
}

/// R86 review L3 and M1 through check-config: the pid file named by
/// another path to the log, and a directory others can write.
#[test]
fn check_config_refuses_a_pid_file_that_is_the_log_and_open_directories() {
    let (d, cfg) = world("file = \"{D}/log/daemon.log\"\npid_file = \"{D}/log/../log/daemon.log\"");
    std::fs::write(d.path().join("log/daemon.log"), "").unwrap();
    chmod(&d.path().join("log/daemon.log"), 0o600);
    refused(&daemon("check-config", &cfg), "log.pid_file");

    let (d, cfg) = world("file = \"{D}/log/daemon.log\"");
    chmod(&d.path().join("log"), 0o777);
    refused(&daemon("check-config", &cfg), "log.file");
    chmod(&d.path().join("log"), 0o700);
}
