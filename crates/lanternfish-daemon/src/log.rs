//! Structured logs (design `e2e.md` §6.3): one JSON object per line on
//! stderr (or a plain `key=value` line in `text` format), with `ts`,
//! `level`, `role` and `event`. Callers pass only ids, counts and paths:
//! never tokens, secrets, request bodies, queries or file content.
//!
//! **The log file (R86).** With `[log] file`, `run` opens that path and
//! puts it on descriptor 2 ([`redirect`]), so every line the process and
//! its children write to stderr (log events, panics, stray messages) goes
//! there. SIGHUP reopens the path ([`reopen`]): a rotator renames the file
//! and signals, and the daemon continues in a new file at the same path.
//! `[log] pid_file` ([`PidFile`]) names the process for that signal. What
//! is written before `run` opens the file (a config error) still goes to
//! the stderr the daemon was started with.

use std::fs::File;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value};

use crate::config::{LogFormat, LogLevel};

static SETTINGS: OnceLock<(LogFormat, LogLevel)> = OnceLock::new();

/// Set the format and level (first call wins).
pub fn init(format: LogFormat, level: LogLevel) {
    let _ = SETTINGS.set((format, level));
}

fn level_str(l: LogLevel) -> &'static str {
    match l {
        LogLevel::Error => "error",
        LogLevel::Warn => "warn",
        LogLevel::Info => "info",
        LogLevel::Debug => "debug",
    }
}

/// Render one line (no trailing newline).
pub fn render(
    format: LogFormat,
    ts: SystemTime,
    level: LogLevel,
    role: &str,
    event: &str,
    fields: &[(&str, Value)],
) -> String {
    let ts_ms = ts
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    match format {
        LogFormat::Json => {
            let mut m = Map::new();
            m.insert(
                "ts".into(),
                Value::from(lanternfish_server::meta::rfc3339(ts)),
            );
            m.insert("ts_ms".into(), Value::from(ts_ms));
            m.insert("level".into(), Value::from(level_str(level)));
            m.insert("role".into(), Value::from(role));
            m.insert("event".into(), Value::from(event));
            for (k, v) in fields {
                m.insert((*k).to_string(), v.clone());
            }
            Value::Object(m).to_string()
        }
        LogFormat::Text => {
            let mut s = format!(
                "{} {} {role} {event}",
                lanternfish_server::meta::rfc3339(ts),
                level_str(level)
            );
            for (k, v) in fields {
                s.push_str(&format!(" {k}={v}"));
            }
            s
        }
    }
}

/// Lines held back by [`hold`]: `None` while not holding.
static HELD: std::sync::Mutex<Option<Vec<String>>> = std::sync::Mutex::new(None);

/// Hold every later event line in memory instead of writing it (R124
/// operator UX, P1): the `principal` CLI writes its log lines after the
/// operator's text, never between a question and its answer. Take them
/// with [`take_held`].
pub fn hold() {
    *HELD.lock().unwrap_or_else(|e| e.into_inner()) = Some(Vec::new());
}

/// The lines held since [`hold`], in order; holding stops.
pub fn take_held() -> Vec<String> {
    HELD.lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .unwrap_or_default()
}

/// Log an event.
pub fn event(level: LogLevel, role: &str, event: &str, fields: &[(&str, Value)]) {
    let (format, max) = SETTINGS
        .get()
        .copied()
        .unwrap_or((LogFormat::Json, LogLevel::Info));
    if level > max {
        return;
    }
    let line = render(format, SystemTime::now(), level, role, event, fields);
    if let Some(held) = HELD.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        held.push(line);
        return;
    }
    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "{line}");
}

/// Which file a rule is for: the log (it names repos, refs and principals:
/// group read at most) or the pid file (public).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Log,
    Pid,
}

/// The rule an existing log or pid file meets: a regular file (never a
/// link, a FIFO or a device), with exactly one name (a hard link to the
/// store or a secret is never appended to or truncated), owned by `euid`,
/// writable by nobody else; a log is also unreadable by others (0600 or
/// 0640).
fn check_log_md(md: &std::fs::Metadata, p: &Path, euid: u32, kind: Kind) -> Result<()> {
    ensure!(
        md.file_type().is_file(),
        "{} is not a regular file (a symlink, FIFO or device is refused)",
        p.display()
    );
    ensure!(
        md.nlink() == 1,
        "{} has {} hard links; it must have one (a hard link to another file is refused)",
        p.display(),
        md.nlink()
    );
    ensure!(
        md.uid() == euid,
        "{} is owned by uid {}; it must be owned by uid {euid} (the daemon)",
        p.display(),
        md.uid()
    );
    let mode = md.mode() & 0o7777;
    ensure!(
        mode & 0o022 == 0,
        "{} has mode {mode:o}; it must not be group- or other-writable",
        p.display()
    );
    if kind == Kind::Log {
        ensure!(
            mode & 0o007 == 0,
            "{} has mode {mode:o}; a log names repos, refs and principals: 0600 or 0640, no \
             other access",
            p.display()
        );
    }
    Ok(())
}

fn ids_for(euid: u32) -> lanternfish_scm::secfile::Ids {
    lanternfish_scm::secfile::Ids {
        euid,
        ..lanternfish_scm::secfile::Ids::current()
    }
}

/// What `check-config` checks about a log (`kind`) or pid file, creating
/// nothing: an absolute path whose directory passes the secret-directory
/// rule ([`lanternfish_scm::secfile::check_entry_dir`]); an existing file
/// meets [`check_log_md`] (looked at without following a link).
pub fn check_file_path(p: &Path, euid: u32) -> Result<()> {
    check_file_path_as(p, euid, Kind::Log)
}

pub fn check_file_path_as(p: &Path, euid: u32, kind: Kind) -> Result<()> {
    ensure!(p.is_absolute(), "{} is not absolute", p.display());
    lanternfish_scm::secfile::check_entry_dir(p, ids_for(euid))?;
    match std::fs::symlink_metadata(p) {
        Ok(md) => check_log_md(&md, p, euid, kind),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| p.display().to_string()),
    }
}

/// Clear `O_NONBLOCK` (set only so that opening a FIFO cannot block) once
/// the descriptor is known to be a regular file.
fn blocking(f: &File, p: &Path) -> Result<()> {
    // SAFETY: fcntl on a descriptor this function borrows.
    #[allow(unsafe_code)]
    let r = unsafe {
        let fl = libc::fcntl(f.as_raw_fd(), libc::F_GETFL);
        if fl < 0 {
            fl
        } else {
            libc::fcntl(f.as_raw_fd(), libc::F_SETFL, fl & !libc::O_NONBLOCK)
        }
    };
    if r < 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("fcntl {}", p.display()));
    }
    Ok(())
}

/// Open the log file for appending: its directory checked, created 0600
/// (under the umask) when absent, never through a link, never blocking on
/// a FIFO (`O_NONBLOCK`), then checked on the open descriptor.
pub fn open_log_file(p: &Path, euid: u32) -> Result<File> {
    lanternfish_scm::secfile::check_entry_dir(p, ids_for(euid))?;
    let f = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(p)
        .with_context(|| format!("opening {}", p.display()))?;
    let md = f
        .metadata()
        .with_context(|| format!("stat {}", p.display()))?;
    check_log_md(&md, p, euid, Kind::Log)?;
    blocking(&f, p)?;
    Ok(f)
}

static LOG_FILE: OnceLock<PathBuf> = OnceLock::new();

/// Put `f` on descriptor 2. `dup2` replaces the descriptor atomically: a
/// concurrent write lands in the old file or the new one, never nowhere.
/// The copy has no close-on-exec flag, so children inherit it as stderr.
fn onto_stderr(f: &File) -> Result<()> {
    // SAFETY: dup2 on a descriptor this function borrows, onto 2.
    #[allow(unsafe_code)]
    let r = unsafe { libc::dup2(f.as_raw_fd(), 2) };
    if r < 0 {
        return Err(std::io::Error::last_os_error()).context("dup2 onto stderr");
    }
    Ok(())
}

/// A copy of the stderr the process was started with (launchd's
/// `StandardErrorPath`), kept by [`redirect`]: a failed reopen is reported
/// there too, since the old file may already be gone (R86 review M2).
static ORIGINAL_STDERR: OnceLock<File> = OnceLock::new();

/// `run`: open `[log] file` and make it the process's stderr. Once.
pub fn redirect(p: &Path) -> Result<()> {
    let euid = lanternfish_scm::secfile::Ids::current().euid;
    let f = open_log_file(p, euid)?;
    // SAFETY: fcntl(F_DUPFD_CLOEXEC) on descriptor 2; the new descriptor
    // is owned by the File built from it.
    #[allow(unsafe_code)]
    let orig = unsafe {
        let fd = libc::fcntl(2, libc::F_DUPFD_CLOEXEC, 3);
        if fd < 0 {
            return Err(std::io::Error::last_os_error()).context("keeping the original stderr");
        }
        <File as std::os::fd::FromRawFd>::from_raw_fd(fd)
    };
    let _ = ORIGINAL_STDERR.set(orig);
    onto_stderr(&f)?;
    if LOG_FILE.set(p.to_path_buf()).is_err() {
        bail!("the log file is already set");
    }
    Ok(())
}

/// SIGHUP: open the configured path again (a rotator renamed the file)
/// and switch stderr to it. `None` without a log file. On an error the
/// old descriptor stays in place; the caller reports the error with
/// [`event_everywhere`], since the old file may already be gone.
///
/// Known and harmless (R86 review L1): a line being written while the
/// descriptor is swapped can end in the old file without its newline,
/// with the newline starting the new file. JSON-lines readers should skip
/// an empty line.
pub fn reopen() -> Option<Result<PathBuf>> {
    let p = LOG_FILE.get()?;
    let euid = lanternfish_scm::secfile::Ids::current().euid;
    Some(
        open_log_file(p, euid)
            .and_then(|f| onto_stderr(&f))
            .map(|()| p.clone()),
    )
}

static EARLY_SIGHUP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn note_sighup(_: libc::c_int) {
    // Async-signal-safe: one atomic store.
    EARLY_SIGHUP.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// From the top of `run` until the runtime installs its own handler,
/// SIGHUP's default action (end the process) must not apply: a rotator
/// signals whenever it rotates, startup included. This handler only notes
/// the signal ([`take_early_sighup`]). It is a handler, not `SIG_IGN`, so
/// children started meanwhile get the default disposition back at exec.
pub fn hold_sighup() -> Result<()> {
    // SAFETY: a zeroed sigaction with a handler that does one atomic store;
    // installed for SIGHUP only.
    #[allow(unsafe_code)]
    let r = unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = note_sighup as extern "C" fn(libc::c_int) as usize;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGHUP, &sa, std::ptr::null_mut())
    };
    if r != 0 {
        return Err(std::io::Error::last_os_error()).context("installing the SIGHUP handler");
    }
    Ok(())
}

/// Whether a SIGHUP arrived while [`hold_sighup`]'s handler was in place
/// (and clear the note).
pub fn take_early_sighup() -> bool {
    EARLY_SIGHUP.swap(false, std::sync::atomic::Ordering::SeqCst)
}

/// Log an event to the current log and, when [`redirect`] moved stderr, to
/// the original stderr as well (a failed reopen: R86 review M2).
pub fn event_everywhere(level: LogLevel, role: &str, ev: &str, fields: &[(&str, Value)]) {
    event(level, role, ev, fields);
    if let Some(mut f) = ORIGINAL_STDERR.get() {
        let (format, _) = SETTINGS
            .get()
            .copied()
            .unwrap_or((LogFormat::Json, LogLevel::Info));
        let line = render(format, SystemTime::now(), level, role, ev, fields);
        let _ = f.write_all(format!("{line}\n").as_bytes());
    }
}

/// The `(dev, ino)` of the current log file (descriptor 2), when
/// [`redirect`] set one: the pid file must never be that file.
pub fn log_file_id() -> Option<(u64, u64)> {
    LOG_FILE.get()?;
    // SAFETY: a borrowed view of descriptor 2, never closed here.
    #[allow(unsafe_code)]
    let f =
        std::mem::ManuallyDrop::new(unsafe { <File as std::os::fd::FromRawFd>::from_raw_fd(2) });
    let md = f.metadata().ok()?;
    Some((md.dev(), md.ino()))
}

/// `[log] pid_file`: holds the daemon's pid while it runs, under an
/// exclusive lock (two daemons configured with one pid file: the second
/// refuses to start). Removed when dropped, if the path still names this
/// file (a clean stop, or `run` returning an error).
#[derive(Debug)]
pub struct PidFile {
    path: PathBuf,
    file: File,
}

impl PidFile {
    pub fn create(p: &Path) -> Result<PidFile> {
        Self::create_avoiding(p, None)
    }

    /// [`PidFile::create`], refusing the file whose `(dev, ino)` is
    /// `avoid` (the log: `run` passes [`log_file_id`]) before anything is
    /// truncated.
    pub fn create_avoiding(p: &Path, avoid: Option<(u64, u64)>) -> Result<PidFile> {
        let euid = lanternfish_scm::secfile::Ids::current().euid;
        lanternfish_scm::secfile::check_entry_dir(p, ids_for(euid))?;
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o644)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(p)
            .with_context(|| format!("opening {}", p.display()))?;
        let md = file
            .metadata()
            .with_context(|| format!("stat {}", p.display()))?;
        check_log_md(&md, p, euid, Kind::Pid)?;
        ensure!(
            avoid != Some((md.dev(), md.ino())),
            "{} is the log file (log.pid_file must be another file)",
            p.display()
        );
        blocking(&file, p)?;
        // SAFETY: flock on a descriptor this function owns.
        #[allow(unsafe_code)]
        let r = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if r != 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
                bail!(
                    "{} is held by another running daemon: give each process its own pid_file",
                    p.display()
                );
            }
            return Err(e).with_context(|| format!("locking {}", p.display()));
        }
        file.set_len(0)
            .with_context(|| format!("truncating {}", p.display()))?;
        writeln!(file, "{}", std::process::id())
            .and_then(|()| file.sync_all())
            .with_context(|| format!("writing {}", p.display()))?;
        Ok(PidFile {
            path: p.to_path_buf(),
            file,
        })
    }
}

impl Drop for PidFile {
    fn drop(&mut self) {
        let ours = match (std::fs::symlink_metadata(&self.path), self.file.metadata()) {
            (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
            _ => false,
        };
        if ours {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn chmod(p: &Path, m: u32) {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
    }

    #[test]
    fn log_file_rules() {
        let euid = lanternfish_scm::secfile::Ids::current().euid;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("daemon.log");
        check_file_path(&p, euid).unwrap();
        let f = open_log_file(&p, euid).unwrap();
        drop(f);
        assert_eq!(std::fs::metadata(&p).unwrap().mode() & 0o077, 0);
        // Appends, never truncates.
        std::fs::write(&p, "one\n").unwrap();
        writeln!(open_log_file(&p, euid).unwrap(), "two").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "one\ntwo\n");
        // Group- or other-writable, someone else's, a link, a directory.
        for m in [0o620, 0o602, 0o666] {
            chmod(&p, m);
            assert!(open_log_file(&p, euid).is_err(), "{m:o}");
            assert!(check_file_path(&p, euid).is_err(), "{m:o}");
        }
        chmod(&p, 0o640);
        check_file_path(&p, euid).unwrap();
        let e = format!("{:#}", open_log_file(&p, euid.wrapping_add(1)).unwrap_err());
        assert!(e.contains("owned by uid"), "{e}");
        let l = d.path().join("link.log");
        std::os::unix::fs::symlink(&p, &l).unwrap();
        assert!(open_log_file(&l, euid).is_err());
        assert!(check_file_path(&l, euid).is_err());
        assert!(open_log_file(d.path(), euid).is_err());
        // Relative, or in a directory that is not there.
        assert!(check_file_path(Path::new("daemon.log"), euid).is_err());
        assert!(check_file_path(&d.path().join("nope/daemon.log"), euid).is_err());
    }

    fn mkfifo(p: &Path) {
        let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: mkfifo with a NUL-terminated path this test owns.
        #[allow(unsafe_code)]
        let r = unsafe { libc::mkfifo(c.as_ptr(), 0o600) };
        assert_eq!(r, 0, "mkfifo");
    }

    /// R86 review M1: a hard link to another daemon-owned file, a FIFO
    /// (which must not block the open), and a directory others can write.
    #[test]
    fn hard_links_fifos_and_open_directories_are_refused() {
        let euid = lanternfish_scm::secfile::Ids::current().euid;
        let d = tempfile::tempdir().unwrap();
        chmod(d.path(), 0o700);
        // A hard link to "the store": never appended to, never truncated.
        let store = d.path().join("store.db");
        std::fs::write(&store, "precious").unwrap();
        chmod(&store, 0o600);
        let log = d.path().join("daemon.log");
        std::fs::hard_link(&store, &log).unwrap();
        let e = format!("{:#}", open_log_file(&log, euid).unwrap_err());
        assert!(e.contains("link"), "{e}");
        assert!(check_file_path(&log, euid).is_err());
        let pid = d.path().join("daemon.pid");
        std::fs::hard_link(&store, &pid).unwrap();
        assert!(PidFile::create(&pid).is_err());
        assert!(check_file_path(&pid, euid).is_err());
        assert_eq!(std::fs::read_to_string(&store).unwrap(), "precious");
        // A FIFO: refused at once, not a blocked open.
        let fifo = d.path().join("fifo.log");
        mkfifo(&fifo);
        let (tx, rx) = std::sync::mpsc::channel();
        let f2 = fifo.clone();
        std::thread::spawn(move || {
            let _ = tx.send(open_log_file(&f2, euid).is_err());
        });
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(5)),
            Ok(true),
            "open_log_file on a FIFO blocked or succeeded"
        );
        let (tx, rx) = std::sync::mpsc::channel();
        let f3 = fifo.clone();
        std::thread::spawn(move || {
            let _ = tx.send(PidFile::create(&f3).is_err());
        });
        assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(5)), Ok(true));
        // A directory others can write (not sticky): refused for both.
        let open = d.path().join("open");
        std::fs::create_dir(&open).unwrap();
        chmod(&open, 0o777);
        let e = format!(
            "{:#}",
            check_file_path(&open.join("daemon.log"), euid).unwrap_err()
        );
        assert!(e.contains("open"), "{e}");
        assert!(open_log_file(&open.join("daemon.log"), euid).is_err());
        assert!(PidFile::create(&open.join("daemon.pid")).is_err());
        // Sticky, like /tmp: our own new entry is accepted.
        chmod(&open, 0o1777);
        check_file_path(&open.join("daemon.log"), euid).unwrap();
        drop(open_log_file(&open.join("daemon.log"), euid).unwrap());
    }

    /// R86 review L4: an existing log others can read is refused; group
    /// read (0640) is allowed. A pid file may be 0644.
    #[test]
    fn a_log_others_can_read_is_refused() {
        let euid = lanternfish_scm::secfile::Ids::current().euid;
        let d = tempfile::tempdir().unwrap();
        chmod(d.path(), 0o700);
        let log = d.path().join("daemon.log");
        std::fs::write(&log, "").unwrap();
        for m in [0o644, 0o604] {
            chmod(&log, m);
            assert!(open_log_file(&log, euid).is_err(), "{m:o}");
            assert!(check_file_path(&log, euid).is_err(), "{m:o}");
        }
        chmod(&log, 0o640);
        drop(open_log_file(&log, euid).unwrap());
        let pid = d.path().join("daemon.pid");
        std::fs::write(&pid, "").unwrap();
        chmod(&pid, 0o644);
        drop(PidFile::create(&pid).unwrap());
    }

    /// R86 review L3: the pid file is never the log file's inode.
    #[test]
    fn the_pid_file_is_never_the_log() {
        let d = tempfile::tempdir().unwrap();
        chmod(d.path(), 0o700);
        let log = d.path().join("daemon.log");
        std::fs::write(&log, "a log line\n").unwrap();
        chmod(&log, 0o600);
        let md = std::fs::metadata(&log).unwrap();
        let other = d.path().join("sub");
        std::fs::create_dir(&other).unwrap();
        let same = other.join("../daemon.log");
        let e = format!(
            "{:#}",
            PidFile::create_avoiding(&same, Some((md.dev(), md.ino()))).unwrap_err()
        );
        assert!(e.contains("log"), "{e}");
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "a log line\n");
    }

    /// R86 review L6: after `redirect`, a child's stderr and a panic reach
    /// the file. Runs in a copy of this test binary, so this process's
    /// stderr is left alone.
    #[test]
    fn child_stderr_and_panics_reach_the_log_file() {
        const VAR: &str = "LANTERNFISH_LOG_TEST_REDIRECT_TO";
        if let Some(p) = std::env::var_os(VAR) {
            redirect(Path::new(&p)).unwrap();
            let st = std::process::Command::new("/bin/sh")
                .args(["-c", "echo child-stderr-probe >&2"])
                .status()
                .unwrap();
            assert!(st.success());
            panic!("panic-probe");
        }
        let d = tempfile::tempdir().unwrap();
        chmod(d.path(), 0o700);
        let log = d.path().join("daemon.log");
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "log::tests::child_stderr_and_panics_reach_the_log_file",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(VAR, &log)
            .output()
            .unwrap();
        assert!(!out.status.success(), "the probe should have panicked");
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(text.contains("child-stderr-probe"), "{text}");
        assert!(text.contains("panic-probe"), "{text}");
    }

    #[test]
    fn an_early_sighup_is_noted_not_fatal() {
        hold_sighup().unwrap();
        assert!(!take_early_sighup());
        // SAFETY: raise in this process; the handler above is installed.
        #[allow(unsafe_code)]
        let r = unsafe { libc::raise(libc::SIGHUP) };
        assert_eq!(r, 0);
        assert!(take_early_sighup());
        assert!(!take_early_sighup());
    }

    #[test]
    fn pid_file_holds_the_pid_locks_and_goes_on_drop() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("daemon.pid");
        std::fs::write(&p, "99999999\nstale\n").unwrap();
        let pf = PidFile::create(&p).unwrap();
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            format!("{}\n", std::process::id())
        );
        let e = format!("{:#}", PidFile::create(&p).err().unwrap());
        assert!(e.contains("another running daemon"), "{e}");
        drop(pf);
        assert!(!p.exists());
        // Replaced under it (by hand): the new file is not removed.
        let pf = PidFile::create(&p).unwrap();
        std::fs::remove_file(&p).unwrap();
        std::fs::write(&p, "other\n").unwrap();
        drop(pf);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "other\n");
        // A link is refused.
        std::fs::remove_file(&p).unwrap();
        std::os::unix::fs::symlink(d.path().join("x"), &p).unwrap();
        assert!(PidFile::create(&p).is_err());
    }

    #[test]
    fn json_lines_have_the_fixed_fields() {
        let l = render(
            LogFormat::Json,
            SystemTime::UNIX_EPOCH,
            LogLevel::Warn,
            "serve",
            "listening",
            &[("addr", Value::from("127.0.0.1:1"))],
        );
        let v: Value = serde_json::from_str(&l).unwrap();
        assert_eq!(v["level"], "warn");
        assert_eq!(v["role"], "serve");
        assert_eq!(v["event"], "listening");
        assert_eq!(v["addr"], "127.0.0.1:1");
        assert_eq!(v["ts"], "1970-01-01T00:00:00Z");
        assert!(!l.contains('\n'));
    }
}
