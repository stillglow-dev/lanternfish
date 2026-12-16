//! Running the external search tools (ripgrep and GNU grep) over blob files.
//!
//! Both tools run with a cleared environment plus `LC_ALL=C`, by absolute
//! path, in text mode, with the pattern passed through `-e`. They print
//! `path NUL line-number ':' line '\n'` for every matching line; this module
//! parses only the path and the line number (line text, when wanted, is
//! re-read from the blob through [`lanternfish_core::split_lines`]).
//!
//! Exit status 0 means matches, 1 means none. Anything else, or any output
//! on stderr, is a hard error: an empty answer from a failed run (for
//! example PCRE2's backtracking limit) would be a silent false negative.
//!
//! Every run has a deadline. A watchdog thread kills the tool when it
//! passes, and the batch is reported as [`BatchOutcome::TimedOut`] with no
//! hits at all: PCRE2 can backtrack for minutes on one long line (an
//! overlapping `[a-z]+[a-z0-9]+X` on a 600 kB line), and a killed run's
//! partial output must never be mistaken for an answer.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use lanternfish_core::{BlobKey, Query};

use crate::pcre;

/// Absolute path of ripgrep (`$LANTERNFISH_RG` overrides it).
pub fn rg_binary() -> PathBuf {
    std::env::var_os("LANTERNFISH_RG")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/opt/homebrew/bin/rg"))
}

/// Absolute path of GNU grep (`$LANTERNFISH_GREP` overrides it).
pub fn grep_binary() -> PathBuf {
    std::env::var_os("LANTERNFISH_GREP")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/opt/homebrew/bin/ggrep"))
}

/// Which external tool an oracle drives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
// `git grep` is not a Tool: it answers per (repo, ref) from the commit
// itself, bypassing the blob store; see crate::gitgrep.
pub enum Tool {
    /// ripgrep, given [`Query::effective_regex`] verbatim (primary oracle).
    Rg,
    /// GNU grep: `-F` for literals, `-P` (PCRE2) with the pattern translated
    /// by [`pcre::to_pcre2`] for regexes and for literals containing a NUL
    /// (independent oracle).
    Grep,
}

/// A pattern prepared for one tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prepared {
    /// Arguments before `-e`.
    pub flags: Vec<String>,
    /// The `-e` argument.
    pub pattern: String,
}

impl Tool {
    /// The engine name (`rg` or `grep`).
    pub fn name(self) -> &'static str {
        match self {
            Tool::Rg => "rg",
            Tool::Grep => "grep",
        }
    }

    /// The binary this tool runs.
    pub fn binary(self) -> PathBuf {
        match self {
            Tool::Rg => rg_binary(),
            Tool::Grep => grep_binary(),
        }
    }

    /// Build the flags and the pattern for `q`.
    pub fn prepare(self, q: &Query) -> anyhow::Result<Prepared> {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        Ok(match self {
            Tool::Rg => {
                let mut flags = s(&[
                    "--no-config",
                    "-uuu",
                    "--no-ignore",
                    "--text",
                    "--encoding",
                    "none",
                    "--engine",
                    "default",
                    "--no-crlf",
                    "--no-multiline",
                    "--no-heading",
                    "--with-filename",
                    "--line-number",
                    "--null",
                    "--color",
                    "never",
                    "--threads",
                    "1",
                ]);
                flags.push(if q.case_sensitive { "-s" } else { "-i" }.to_owned());
                Prepared {
                    flags,
                    pattern: q.effective_regex(),
                }
            }
            Tool::Grep => {
                let mut flags = s(&[
                    "--text",
                    "--line-number",
                    "--with-filename",
                    "--null",
                    "--color=never",
                ]);
                let pattern = if q.is_regex {
                    flags.push("-P".to_owned());
                    pcre::to_pcre2(&q.pattern, !q.case_sensitive)?
                } else if q.pattern.contains('\0') {
                    // A NUL cannot go in an argument: match the literal
                    // through PCRE2 instead, where it becomes `\x00`.
                    flags.push("-P".to_owned());
                    pcre::to_pcre2(&q.regex_body(), !q.case_sensitive)?
                } else {
                    flags.push("-F".to_owned());
                    q.pattern.clone()
                };
                if !q.case_sensitive {
                    flags.push("-i".to_owned());
                }
                Prepared { flags, pattern }
            }
        })
    }
}

/// Matching line numbers per searched file, in output order.
pub type BatchHits = Vec<(usize, u64)>;

/// How one tool run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchOutcome {
    /// The tool finished: `(index into files, line number)` per match.
    Done(BatchHits),
    /// The deadline passed and the tool was killed. Its partial output is
    /// discarded.
    TimedOut {
        /// How long the tool ran before it was killed.
        after: Duration,
    },
}

/// Default hard cap on one tool run (`$LANTERNFISH_ORACLE_BATCH_TIMEOUT_SECS`
/// overrides it). Generous: a batch of 1024 blobs normally takes well under
/// a second; this only bounds pathological backtracking.
pub const DEFAULT_BATCH_TIMEOUT: Duration = Duration::from_secs(120);

/// The hard per-run cap in force.
pub fn batch_timeout() -> Duration {
    std::env::var("LANTERNFISH_ORACLE_BATCH_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s > 0.0)
        .map_or(DEFAULT_BATCH_TIMEOUT, Duration::from_secs_f64)
}

/// Polls `child` until it exits, `abort` is set or `deadline` passes; kills
/// it in the last two cases. Returns the exit status and whether it was
/// killed for the deadline.
fn watch(
    mut child: Child,
    deadline: Instant,
    abort: &AtomicBool,
) -> (std::io::Result<ExitStatus>, bool) {
    let mut pause = Duration::from_millis(1);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return (Ok(status), false),
            Ok(None) => {}
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return (Err(e), false);
            }
        }
        let now = Instant::now();
        let timed_out = now >= deadline;
        if timed_out || abort.load(Ordering::Relaxed) {
            let _ = child.kill();
            return (child.wait(), timed_out);
        }
        std::thread::sleep(pause.min(deadline - now));
        pause = (pause * 2).min(Duration::from_millis(20));
    }
}

/// How a [`run_watched`] process ended.
#[derive(Debug)]
pub(crate) enum Watched<T> {
    /// It exited on its own (or was stopped after its output failed to
    /// parse; then `parsed` is the error).
    Done {
        /// Exit status.
        status: ExitStatus,
        /// Everything it wrote to stderr.
        stderr: Vec<u8>,
        /// What `parse` made of its stdout.
        parsed: anyhow::Result<T>,
    },
    /// The deadline passed and it was killed; its output is discarded.
    TimedOut,
}

/// Spawn `cmd` with piped stdout/stderr, feed stdout to `parse` on this
/// thread, and kill the process if `deadline` passes (or if `parse`
/// fails, so a tool whose output is no longer read cannot block).
pub(crate) fn run_watched<T>(
    mut cmd: Command,
    name: &str,
    deadline: Instant,
    parse: impl FnOnce(std::process::ChildStdout) -> anyhow::Result<T>,
) -> anyhow::Result<Watched<T>> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawning {name} ({:?})", cmd.get_program()))?;
    let (Some(mut stderr), Some(stdout)) = (child.stderr.take(), child.stdout.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        bail!("{name}: missing stdout/stderr pipe");
    };
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        buf
    });
    let abort = Arc::new(AtomicBool::new(false));
    let watchdog = {
        let abort = Arc::clone(&abort);
        std::thread::spawn(move || watch(child, deadline, &abort))
    };
    let parsed = parse(stdout);
    if parsed.is_err() {
        abort.store(true, Ordering::Relaxed);
    }
    let (status, timed_out) = watchdog
        .join()
        .map_err(|_| anyhow::anyhow!("watchdog panicked"))?;
    let stderr = err_thread
        .join()
        .map_err(|_| anyhow::anyhow!("stderr reader panicked"))?;
    if timed_out {
        return Ok(Watched::TimedOut);
    }
    let status = status.with_context(|| format!("waiting for {name}"))?;
    Ok(Watched::Done {
        status,
        stderr,
        parsed,
    })
}

/// Run `tool` over `files` (paths relative to `cwd`), killing it at
/// `deadline`. Returns `(index into files, line number)` for every matching
/// line, or [`BatchOutcome::TimedOut`].
// TODO(perf, Linux phase): one process spawn per 1024 blobs per query;
// consider a persistent store-wide search or larger batches.
pub fn run_batch(
    tool: Tool,
    prepared: &Prepared,
    cwd: &Path,
    files: &[String],
    deadline: Instant,
) -> anyhow::Result<BatchOutcome> {
    if files.is_empty() {
        return Ok(BatchOutcome::Done(Vec::new()));
    }
    let started = Instant::now();
    let bin = tool.binary();
    let mut cmd = Command::new(&bin);
    cmd.env_clear()
        .env("LC_ALL", "C")
        .current_dir(cwd)
        .args(&prepared.flags)
        .arg("-e")
        .arg(&prepared.pattern)
        .arg("--")
        .args(files);
    let index: HashMap<&[u8], usize> = files
        .iter()
        .enumerate()
        .map(|(i, f)| (f.as_bytes(), i))
        .collect();
    let (status, err, parsed) = match run_watched(cmd, tool.name(), deadline, |stdout| {
        parse_output(BufReader::new(stdout), &index)
    })? {
        Watched::TimedOut => {
            return Ok(BatchOutcome::TimedOut {
                after: started.elapsed(),
            });
        }
        Watched::Done {
            status,
            stderr,
            parsed,
        } => (status, stderr, parsed),
    };
    let hits = parsed.with_context(|| format!("parsing {} output", tool.name()))?;
    let stderr_text = String::from_utf8_lossy(&err);
    match status.code() {
        Some(0 | 1) if err.is_empty() => {}
        _ => bail!(
            "{} failed ({status}) on pattern {:?}: {}",
            tool.name(),
            prepared.pattern,
            stderr_text.trim()
        ),
    }
    if status.code() == Some(1) {
        ensure!(
            hits.is_empty(),
            "{} exited 1 (no match) but printed matches",
            tool.name()
        );
    }
    Ok(BatchOutcome::Done(hits))
}

/// Parse `path NUL lineno ':' text '\n'` records.
fn parse_output(mut r: impl BufRead, index: &HashMap<&[u8], usize>) -> anyhow::Result<BatchHits> {
    let mut out = Vec::new();
    let mut rec = Vec::new();
    loop {
        rec.clear();
        if r.read_until(b'\n', &mut rec)? == 0 {
            break;
        }
        let nul = memchr::memchr(0, &rec).with_context(|| {
            format!(
                "record without NUL separator: {:?}",
                String::from_utf8_lossy(&rec[..rec.len().min(200)])
            )
        })?;
        let path = &rec[..nul];
        let file = *index.get(path).with_context(|| {
            format!(
                "tool reported a file it was not given: {:?}",
                String::from_utf8_lossy(path)
            )
        })?;
        let rest = &rec[nul + 1..];
        let colon = memchr::memchr(b':', rest).context("record without line number")?;
        let digits = std::str::from_utf8(&rest[..colon])?;
        let line: u64 = digits
            .parse()
            .with_context(|| format!("bad line number {digits:?}"))?;
        ensure!(line >= 1, "line number 0");
        out.push((file, line));
    }
    Ok(out)
}

/// Relative store path of a blob as a string (`<algo>/<aa>/<oid>`).
pub fn rel_path(key: &BlobKey) -> String {
    format!("{}/{}/{}", key.algo(), &key.oid()[..2], key.oid())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_records() {
        let files = ["sha1/aa/x".to_owned(), "sha1/bb/y".to_owned()];
        let index: HashMap<&[u8], usize> = files
            .iter()
            .enumerate()
            .map(|(i, f)| (f.as_bytes(), i))
            .collect();
        let out = b"sha1/bb/y\x0012:a:b\x00c\r\nsha1/aa/x\x003:\n";
        let hits = parse_output(&out[..], &index).unwrap();
        assert_eq!(hits, vec![(1, 12), (0, 3)]);
        assert!(parse_output(&b"nope\x001:x\n"[..], &index).is_err());
        assert!(parse_output(&b"sha1/aa/x 1:x\n"[..], &index).is_err());
    }

    #[test]
    fn rel_path_matches_store_layout() {
        let k = BlobKey::sha1("e69de29bb2d1d6434b8b29ae775ad8c2e48c5391").unwrap();
        assert_eq!(Path::new(&rel_path(&k)), k.store_rel_path());
    }
}
