//! Gerrit `stream-events` consumer (design §19.7; slice 11d).
//!
//! The stream has no resume cursor [GR3], so every connect is a gap: the
//! consumer reports [`StreamOutput::Rescan`] right after each successful
//! connect (and on `dropped-output`, an over-long line or an unparseable
//! one), and the caller hints every in-scope project. Changes made before
//! the connect are covered by that rescan; changes after it arrive as
//! events.
//!
//! A spawned `ssh` is not a live subscription: Gerrit registers the
//! listener only after the handshake, authentication and command dispatch,
//! and confirms nothing. [`ProcessSource::connect`] therefore returns only
//! once the child has stayed up for [`ProcessSource::settle`]; a child that
//! exits sooner (wrong key, host-key mismatch, missing Stream Events
//! capability, a restarting server) is a connect **failure**: no rescan,
//! no `expire_acl`, `connect_failures` counts it and backoff grows. The
//! rescan is emitted after the settle, so it starts after the listener is
//! registered whenever setup takes less than `settle` (`ssh` is run with a
//! `ConnectTimeout` below it). A setup slower than `settle` still leaves a
//! window, which the polls cover.
//!
//! - Lines are capped ([`StreamConfig::max_line`], 1 MiB by default) and
//!   parsed with serde's recursion limit; fields may be missing [GR3]. An
//!   event without a project is counted and dropped.
//! - `ref-updated` → [`Hint::Refs`]; on `refs/meta/config` → [`Hint::Acl`]
//!   for the project and every known descendant (All-Projects: the whole
//!   host); `refs/groups/*` on All-Users → [`Hint::AclHost`] (expire every
//!   cached probe); `project-created` → a discovery hint.
//! - The webhooks plugin posts the same JSON, so [`hints_for`] also backs
//!   `parse_hint` for those (operator-managed, `Unmanaged`) deliveries.
//!
//! Transport: the stream needs SSH, which the process rules allow only
//! after merge item M4. [`SshStream`] builds the hardened `ssh` command and
//! refuses to run unless the operator enabled M4 for the host; the
//! consumer itself runs over any [`LineSource`], so tests drive it with a
//! scripted source or a local program.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read};
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde::Deserialize;

use super::acl::{ALL_PROJECTS, ALL_USERS};
use super::wire::valid_project;
use crate::host::Hint;
use crate::model::HostRepoId;

/// One parsed stream line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEvent {
    RefUpdated {
        project: String,
        ref_name: String,
    },
    ProjectCreated {
        project: String,
    },
    /// The server dropped events for this connection.
    DroppedOutput,
    /// An event type we do not subscribe to or need.
    Ignored {
        kind: String,
    },
    /// A ref or project event without a (valid) project: counted, dropped.
    NoProject,
}

#[derive(Deserialize)]
struct WEvent {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(rename = "refUpdate", default)]
    ref_update: Option<WRefUpdate>,
    #[serde(rename = "projectName", default)]
    project_name: Option<String>,
}

#[derive(Deserialize)]
struct WRefUpdate {
    #[serde(rename = "refName", default)]
    ref_name: Option<String>,
    #[serde(default)]
    project: Option<String>,
}

/// Parse one line (or one webhook body).
pub fn parse_event(line: &[u8]) -> Result<StreamEvent, String> {
    let w: WEvent = serde_json::from_slice(line)
        .map_err(|e| format!("bad event JSON ({})", crate::hosts::json_error(&e)))?;
    let kind = w.kind.ok_or("event without type")?;
    let project = |p: Option<String>| p.filter(|p| valid_project(p));
    Ok(match kind.as_str() {
        "ref-updated" => {
            let Some(u) = w.ref_update else {
                return Ok(StreamEvent::NoProject);
            };
            match (project(u.project), u.ref_name) {
                (Some(project), Some(ref_name)) => StreamEvent::RefUpdated { project, ref_name },
                _ => StreamEvent::NoProject,
            }
        }
        "project-created" => match project(w.project_name) {
            Some(project) => StreamEvent::ProjectCreated { project },
            None => StreamEvent::NoProject,
        },
        "dropped-output" => StreamEvent::DroppedOutput,
        _ => StreamEvent::Ignored { kind },
    })
}

/// Projects whose chain includes `root` (transitively), from `child →
/// parent` links.
pub fn descendants(root: &str, parents: &BTreeMap<String, String>) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut frontier = vec![root.to_string()];
    while let Some(p) = frontier.pop() {
        for (child, parent) in parents {
            if parent == &p && out.insert(child.clone()) {
                frontier.push(child.clone());
            }
        }
    }
    out
}

/// The hints an event means. `parents` is the host's known parent map.
pub fn hints_for(ev: &StreamEvent, parents: &BTreeMap<String, String>) -> Vec<Hint> {
    let repo = |p: &str| HostRepoId::new(p).ok();
    match ev {
        StreamEvent::RefUpdated { project, ref_name } => {
            if project == ALL_USERS {
                return if ref_name.starts_with("refs/groups/") {
                    vec![Hint::AclHost]
                } else {
                    vec![]
                };
            }
            if ref_name == "refs/meta/config" {
                if project == ALL_PROJECTS {
                    return vec![Hint::AclHost];
                }
                let mut ps = descendants(project, parents);
                ps.insert(project.clone());
                return ps
                    .iter()
                    .filter_map(|p| repo(p))
                    .map(|repo| Hint::Acl { repo })
                    .collect();
            }
            if project == ALL_PROJECTS {
                return vec![];
            }
            repo(project)
                .map(|repo| vec![Hint::Refs { repo }])
                .unwrap_or_default()
        }
        StreamEvent::ProjectCreated { project } => repo(project)
            .map(|repo| vec![Hint::RepoLifecycle { repo }])
            .unwrap_or_default(),
        StreamEvent::DroppedOutput | StreamEvent::Ignored { .. } | StreamEvent::NoProject => {
            vec![]
        }
    }
}

/// Why the caller must rescan every in-scope project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GapReason {
    /// A (re)connect: everything before it may have been missed.
    Connected,
    DroppedOutput,
    OverlongLine,
    Unparseable,
}

/// What the consumer reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamOutput {
    Rescan { reason: GapReason },
    Event(StreamEvent),
}

/// Something that yields the stream's lines for one connection.
pub trait LineSource: Send {
    fn connect(&mut self) -> std::io::Result<Box<dyn BufRead + Send>>;
}

/// Consumer settings.
#[derive(Debug, Clone)]
pub struct StreamConfig {
    pub max_line: usize,
    pub backoff_min: Duration,
    pub backoff_max: Duration,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            max_line: 1 << 20,
            backoff_min: Duration::from_secs(1),
            backoff_max: Duration::from_secs(300),
        }
    }
}

/// Counters (metrics; health reads `connected`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamStats {
    pub connects: u64,
    pub connect_failures: u64,
    pub events: u64,
    pub gaps: u64,
    pub no_project: u64,
    pub overlong: u64,
    pub connected: bool,
}

enum Line {
    Full(Vec<u8>),
    Overlong,
}

/// Read one `\n`-terminated line of at most `max` bytes; a longer one is
/// skipped to its end and reported as [`Line::Overlong`].
fn read_line(r: &mut dyn BufRead, max: usize) -> std::io::Result<Option<Line>> {
    let mut buf = Vec::new();
    let mut over = false;
    loop {
        let chunk = r.fill_buf()?;
        if chunk.is_empty() {
            // EOF: a partial last line is dropped as a gap would be (the
            // next connect rescans anyway).
            return Ok(None);
        }
        let (take, done) = match chunk.iter().position(|b| *b == b'\n') {
            Some(i) => (i + 1, true),
            None => (chunk.len(), false),
        };
        if !over {
            let body = if done {
                &chunk[..take - 1]
            } else {
                &chunk[..take]
            };
            if buf.len() + body.len() > max {
                over = true;
                buf.clear();
            } else {
                buf.extend_from_slice(body);
            }
        }
        r.consume(take);
        if done {
            return Ok(Some(if over {
                Line::Overlong
            } else {
                Line::Full(buf)
            }));
        }
    }
}

/// The long-lived consumer of one host's stream.
#[derive(Debug)]
pub struct StreamConsumer<S: LineSource> {
    source: S,
    cfg: StreamConfig,
    pub stats: StreamStats,
}

impl<S: LineSource> StreamConsumer<S> {
    pub fn new(source: S, cfg: StreamConfig) -> Self {
        Self {
            source,
            cfg,
            stats: StreamStats::default(),
        }
    }

    /// Connect, read and reconnect with backoff until `out` breaks.
    /// `sleep` waits between connections (tests pass a recorder).
    pub fn run(
        &mut self,
        sleep: &mut dyn FnMut(Duration),
        out: &mut dyn FnMut(StreamOutput) -> ControlFlow<()>,
    ) {
        let mut backoff = self.cfg.backoff_min;
        loop {
            match self.source.connect() {
                Err(_) => {
                    self.stats.connect_failures += 1;
                }
                Ok(mut reader) => {
                    self.stats.connects += 1;
                    self.stats.connected = true;
                    self.stats.gaps += 1;
                    if out(StreamOutput::Rescan {
                        reason: GapReason::Connected,
                    })
                    .is_break()
                    {
                        self.stats.connected = false;
                        return;
                    }
                    let mut lines = 0u64;
                    let stop = self.read_all(&mut *reader, &mut lines, out);
                    self.stats.connected = false;
                    if stop {
                        return;
                    }
                    // Only a connection that carried something resets the
                    // backoff: a server that accepts and hangs up at once
                    // must not be hammered.
                    if lines > 0 {
                        backoff = self.cfg.backoff_min;
                    }
                }
            }
            sleep(backoff);
            backoff = (backoff * 2).min(self.cfg.backoff_max);
        }
    }

    /// Read one connection to its end; true when `out` asked to stop.
    fn read_all(
        &mut self,
        reader: &mut dyn BufRead,
        lines: &mut u64,
        out: &mut dyn FnMut(StreamOutput) -> ControlFlow<()>,
    ) -> bool {
        loop {
            let line = match read_line(reader, self.cfg.max_line) {
                Ok(Some(l)) => l,
                Ok(None) | Err(_) => return false,
            };
            *lines += 1;
            let o = match line {
                Line::Overlong => {
                    self.stats.overlong += 1;
                    self.stats.gaps += 1;
                    StreamOutput::Rescan {
                        reason: GapReason::OverlongLine,
                    }
                }
                Line::Full(b) if b.iter().all(u8::is_ascii_whitespace) => continue,
                Line::Full(b) => match parse_event(&b) {
                    Err(_) => {
                        self.stats.gaps += 1;
                        StreamOutput::Rescan {
                            reason: GapReason::Unparseable,
                        }
                    }
                    Ok(StreamEvent::DroppedOutput) => {
                        self.stats.gaps += 1;
                        StreamOutput::Rescan {
                            reason: GapReason::DroppedOutput,
                        }
                    }
                    Ok(StreamEvent::NoProject) => {
                        self.stats.no_project += 1;
                        continue;
                    }
                    Ok(StreamEvent::Ignored { .. }) => continue,
                    Ok(ev) => {
                        self.stats.events += 1;
                        StreamOutput::Event(ev)
                    }
                },
            };
            if out(o).is_break() {
                return true;
            }
        }
    }
}

/// A child process whose stdout is the stream. Dropping it kills the child.
struct ChildReader {
    child: Child,
}

impl Read for ChildReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self.child.stdout.as_mut() {
            Some(s) => s.read(buf),
            None => Ok(0),
        }
    }
}

impl Drop for ChildReader {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// How long a stream child must stay up before it counts as connected.
pub const DEFAULT_SETTLE: Duration = Duration::from_secs(15);
/// `ssh -o ConnectTimeout` (seconds); kept below [`DEFAULT_SETTLE`].
pub const SSH_CONNECT_TIMEOUT_SECS: u64 = 10;

/// A [`LineSource`] that runs a program with a cleared environment and
/// reads its stdout.
#[derive(Debug, Clone)]
pub struct ProcessSource {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    /// The child must still be running this long after the spawn before
    /// `connect` succeeds (module docs). Lines it writes meanwhile wait in
    /// the pipe and are read after the consumer's rescan.
    pub settle: Duration,
}

impl LineSource for ProcessSource {
    fn connect(&mut self) -> std::io::Result<Box<dyn BufRead + Send>> {
        let child = Command::new(&self.program)
            .args(&self.args)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        // Dropping the reader kills and reaps the child on every path.
        let mut reader = ChildReader { child };
        let start = std::time::Instant::now();
        loop {
            if let Some(status) = reader.child.try_wait()? {
                return Err(std::io::Error::other(format!(
                    "stream process exited before it settled: {status}"
                )));
            }
            let left = self.settle.saturating_sub(start.elapsed());
            if left.is_zero() {
                return Ok(Box::new(BufReader::new(reader)));
            }
            std::thread::sleep(left.min(Duration::from_millis(50)));
        }
    }
}

/// The hardened `ssh … gerrit stream-events` command (merge item M4).
#[derive(Debug, Clone)]
pub struct SshStream {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub identity_file: PathBuf,
    /// The pinned host key; host keys are never learned.
    pub known_hosts: PathBuf,
    /// The operator enabled SSH for this host under M4. Off by default:
    /// without it [`SshStream::source`] refuses, and the host polls.
    pub m4_enabled: bool,
    pub program: PathBuf,
    /// [`ProcessSource::settle`]; [`DEFAULT_SETTLE`] unless tuned. Must
    /// exceed the ssh connect timeout.
    pub settle: Duration,
}

fn ssh_word_ok(s: &str, extra: &[u8]) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && s.len() <= 255
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b) || extra.contains(&b))
}

impl SshStream {
    /// The process source, or why it may not run.
    pub fn source(&self) -> Result<ProcessSource, String> {
        if !self.m4_enabled {
            return Err("gerrit stream-events needs SSH, which waits for merge item M4".into());
        }
        if !ssh_word_ok(&self.host, b":") || !ssh_word_ok(&self.user, b"") {
            return Err("invalid ssh host or user".into());
        }
        if self.settle <= Duration::from_secs(SSH_CONNECT_TIMEOUT_SECS) {
            return Err("stream settle must exceed the ssh connect timeout".into());
        }
        for p in [&self.identity_file, &self.known_hosts] {
            if !p.is_absolute() || p.to_string_lossy().chars().any(char::is_control) {
                return Err("ssh key and known_hosts paths must be absolute".into());
            }
        }
        let o = |s: String| -> [OsString; 2] { ["-o".into(), s.into()] };
        let mut args: Vec<OsString> = vec!["-F".into(), "/dev/null".into()];
        for opt in [
            "BatchMode=yes".to_string(),
            "ProxyCommand=none".to_string(),
            "ProxyJump=none".to_string(),
            "StrictHostKeyChecking=yes".to_string(),
            format!("UserKnownHostsFile={}", self.known_hosts.display()),
            "GlobalKnownHostsFile=/dev/null".to_string(),
            "UpdateHostKeys=no".to_string(),
            "IdentitiesOnly=yes".to_string(),
            "IdentityAgent=none".to_string(),
            "ForwardAgent=no".to_string(),
            "ClearAllForwardings=yes".to_string(),
            "PermitLocalCommand=no".to_string(),
            "ServerAliveInterval=30".to_string(),
            "ServerAliveCountMax=3".to_string(),
            format!("ConnectTimeout={SSH_CONNECT_TIMEOUT_SECS}"),
        ] {
            args.extend(o(opt));
        }
        args.push("-i".into());
        args.push(self.identity_file.clone().into_os_string());
        args.push("-p".into());
        args.push(self.port.to_string().into());
        args.push("-l".into());
        args.push(self.user.clone().into());
        args.push("--".into());
        args.push(self.host.clone().into());
        for a in [
            "gerrit",
            "stream-events",
            "-s",
            "ref-updated",
            "-s",
            "project-created",
        ] {
            args.push(a.into());
        }
        Ok(ProcessSource {
            program: self.program.clone(),
            args,
            settle: self.settle,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io::Cursor;

    fn ev(line: &str) -> StreamEvent {
        parse_event(line.as_bytes()).unwrap()
    }

    #[test]
    fn parses_documented_events_and_missing_fields() {
        let ru = r#"{"type":"ref-updated","submitter":{"name":"a"},"refUpdate":{"oldRev":"0","newRev":"1","refName":"refs/heads/main","project":"monorepo"},"eventCreatedOn":1}"#;
        assert_eq!(
            ev(ru),
            StreamEvent::RefUpdated {
                project: "monorepo".into(),
                ref_name: "refs/heads/main".into()
            }
        );
        assert_eq!(
            ev(r#"{"type":"project-created","projectName":"new/p","headName":"refs/heads/main"}"#),
            StreamEvent::ProjectCreated {
                project: "new/p".into()
            }
        );
        assert_eq!(
            ev(r#"{"type":"dropped-output"}"#),
            StreamEvent::DroppedOutput
        );
        assert_eq!(ev(r#"{"type":"ref-updated"}"#), StreamEvent::NoProject);
        assert_eq!(
            ev(r#"{"type":"ref-updated","refUpdate":{"refName":"refs/heads/x","project":"../x"}}"#),
            StreamEvent::NoProject
        );
        assert_eq!(
            ev(r#"{"type":"comment-added","change":{}}"#),
            StreamEvent::Ignored {
                kind: "comment-added".into()
            }
        );
        assert!(parse_event(b"{\"refUpdate\":{}}").is_err());
        assert!(parse_event(b"not json").is_err());
        // Depth bomb: serde's recursion limit refuses it.
        let deep = format!("{}{}", "[".repeat(10_000), "]".repeat(10_000));
        assert!(parse_event(deep.as_bytes()).is_err());
    }

    /// Fuzz-style: no byte string panics the parser or the line reader.
    #[test]
    fn parser_and_reader_never_panic() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        for _ in 0..2000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let len = (seed % 64) as usize;
            let alphabet = b"{}[]\":,ab\\\n -0123456789typerefUpdatprojc";
            let bytes: Vec<u8> = (0..len)
                .map(|i| alphabet[((seed >> (i % 50)) as usize + i) % alphabet.len()])
                .collect();
            let _ = parse_event(&bytes);
            let mut r = Cursor::new(bytes);
            while let Ok(Some(_)) = read_line(&mut r, 8) {}
        }
    }

    #[test]
    fn hints_map_acl_and_group_changes() {
        let parents: BTreeMap<String, String> = [
            ("monorepo".to_string(), ALL_PROJECTS.to_string()),
            ("monorepo-child".to_string(), "monorepo".to_string()),
            ("grandchild".to_string(), "monorepo-child".to_string()),
            ("core-api".to_string(), ALL_PROJECTS.to_string()),
        ]
        .into();
        let h = |p: &str, r: &str| {
            hints_for(
                &StreamEvent::RefUpdated {
                    project: p.into(),
                    ref_name: r.into(),
                },
                &parents,
            )
        };
        let id = |s: &str| HostRepoId::new(s).unwrap();
        assert_eq!(
            h("core-api", "refs/heads/main"),
            vec![Hint::Refs {
                repo: id("core-api")
            }]
        );
        assert_eq!(
            h("monorepo", "refs/meta/config"),
            vec![
                Hint::Acl {
                    repo: id("grandchild")
                },
                Hint::Acl {
                    repo: id("monorepo")
                },
                Hint::Acl {
                    repo: id("monorepo-child")
                },
            ]
        );
        assert_eq!(h(ALL_PROJECTS, "refs/meta/config"), vec![Hint::AclHost]);
        assert_eq!(h(ALL_USERS, "refs/groups/ab/abcd"), vec![Hint::AclHost]);
        assert!(h(ALL_USERS, "refs/users/01/1000001").is_empty());
        assert!(h(ALL_PROJECTS, "refs/heads/x").is_empty());
        assert_eq!(
            hints_for(
                &StreamEvent::ProjectCreated {
                    project: "n".into()
                },
                &parents
            ),
            vec![Hint::RepoLifecycle { repo: id("n") }]
        );
    }

    /// A scripted source: each connect yields the next script, or fails.
    struct Script(VecDeque<Option<String>>);
    impl LineSource for Script {
        fn connect(&mut self) -> std::io::Result<Box<dyn BufRead + Send>> {
            match self.0.pop_front() {
                Some(Some(s)) => Ok(Box::new(Cursor::new(s.into_bytes()))),
                _ => Err(std::io::Error::other("refused")),
            }
        }
    }

    /// Every (re)connect and every gap asks for a full rescan; backoff
    /// grows while connections fail or carry nothing, and resets after a
    /// connection that delivered lines.
    #[test]
    fn reconnects_rescan_and_back_off() {
        let ru = |p: &str| {
            format!(
                "{{\"type\":\"ref-updated\",\"refUpdate\":{{\"refName\":\"refs/heads/main\",\"project\":\"{p}\"}}}}\n"
            )
        };
        let long = format!("{{\"type\":\"x\",\"pad\":\"{}\"}}\n", "z".repeat(100));
        let script = Script(
            [
                Some(format!(
                    "{}{}{}",
                    ru("a"),
                    "{\"type\":\"dropped-output\"}\n",
                    ru("b")
                )),
                None,
                Some(String::new()),
                Some(format!(
                    "{long}garbage\n{{\"type\":\"ref-updated\"}}\n\n{}",
                    ru("c")
                )),
            ]
            .into(),
        );
        let mut c = StreamConsumer::new(
            script,
            StreamConfig {
                max_line: 96,
                backoff_min: Duration::from_secs(1),
                backoff_max: Duration::from_secs(4),
            },
        );
        let mut outs = Vec::new();
        let mut sleeps = Vec::new();
        c.run(&mut |d| sleeps.push(d), &mut |o| {
            outs.push(o);
            if outs.len() == 9 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        let rescan = |r| StreamOutput::Rescan { reason: r };
        let refs = |p: &str| {
            StreamOutput::Event(StreamEvent::RefUpdated {
                project: p.into(),
                ref_name: "refs/heads/main".into(),
            })
        };
        assert_eq!(
            outs[..8],
            [
                rescan(GapReason::Connected),
                refs("a"),
                rescan(GapReason::DroppedOutput),
                refs("b"),
                // connect refused: nothing; then an empty connection.
                rescan(GapReason::Connected),
                rescan(GapReason::Connected),
                rescan(GapReason::OverlongLine),
                rescan(GapReason::Unparseable),
            ]
        );
        assert_eq!(outs[8], refs("c"));
        assert_eq!(c.stats.no_project, 1);
        assert_eq!(c.stats.connect_failures, 1, "{:?}", c.stats);
        // After conn 1 (lines): 1s; refused: 2s; the empty connection does
        // not reset: 4s (the cap).
        assert_eq!(
            sleeps,
            [
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(4)
            ]
        );
    }

    /// A child that exits before it settles (ssh with a rotated key, a
    /// host-key mismatch, a missing capability) is a connect failure: the
    /// consumer emits no rescan for it and counts `connect_failures`.
    #[test]
    fn a_child_that_exits_before_settling_is_a_connect_failure() {
        let mut src = ProcessSource {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "exit 255".into()],
            settle: Duration::from_millis(500),
        };
        let t0 = std::time::Instant::now();
        assert!(src.connect().is_err());
        assert!(t0.elapsed() < Duration::from_secs(5));
        // Through the consumer: two failing attempts, then a scripted
        // connection so the run can end. No rescan for the failures.
        struct Then {
            fail: ProcessSource,
            left: u32,
        }
        impl LineSource for Then {
            fn connect(&mut self) -> std::io::Result<Box<dyn BufRead + Send>> {
                if self.left > 0 {
                    self.left -= 1;
                    return self.fail.connect();
                }
                Ok(Box::new(Cursor::new(b"{\"type\":\"x\"}\n".to_vec())))
            }
        }
        let mut c = StreamConsumer::new(Then { fail: src, left: 2 }, StreamConfig::default());
        let mut outs = Vec::new();
        let mut sleeps = Vec::new();
        c.run(&mut |d| sleeps.push(d), &mut |o| {
            outs.push(o);
            ControlFlow::Break(())
        });
        assert_eq!(
            outs,
            [StreamOutput::Rescan {
                reason: GapReason::Connected
            }]
        );
        assert_eq!(c.stats.connect_failures, 2);
        assert_eq!(c.stats.connects, 1);
        assert_eq!(sleeps, [Duration::from_secs(1), Duration::from_secs(2)]);
    }

    /// The real spawn path, with a local program standing in for ssh. The
    /// connect returns only after the settle, so the rescan comes after
    /// the child has been up that long; lines written meanwhile follow it.
    #[test]
    fn process_source_reads_a_child_and_reconnects() {
        let line =
            r#"{"type":"ref-updated","refUpdate":{"refName":"refs/heads/main","project":"p"}}"#;
        let settle = Duration::from_millis(300);
        let src = ProcessSource {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                format!("printf '%s\\n' '{line}'; sleep 1").into(),
            ],
            settle,
        };
        let t0 = std::time::Instant::now();
        let mut first_at = None;
        let mut c = StreamConsumer::new(src, StreamConfig::default());
        let mut outs = Vec::new();
        c.run(&mut |_| {}, &mut |o| {
            first_at.get_or_insert_with(|| t0.elapsed());
            outs.push(o);
            if outs.len() == 4 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        assert!(matches!(
            outs[0],
            StreamOutput::Rescan {
                reason: GapReason::Connected
            }
        ));
        assert!(
            matches!(&outs[1], StreamOutput::Event(StreamEvent::RefUpdated { project, .. }) if project == "p")
        );
        // The child exited (EOF); the reconnect rescans again.
        assert!(matches!(
            outs[2],
            StreamOutput::Rescan {
                reason: GapReason::Connected
            }
        ));
        assert_eq!(c.stats.connects, 2);
        assert_eq!(c.stats.connect_failures, 0);
        assert!(first_at.unwrap() >= settle, "rescan before the settle");
    }

    #[test]
    fn ssh_command_is_hardened_and_gated_on_m4() {
        let mut s = SshStream {
            host: "gerrit.example.test".into(),
            port: 29418,
            user: "lanternfish-sync".into(),
            identity_file: "/keys/id_ed25519".into(),
            known_hosts: "/keys/known_hosts".into(),
            m4_enabled: false,
            program: "ssh".into(),
            settle: DEFAULT_SETTLE,
        };
        assert!(s.source().is_err(), "off until M4");
        s.m4_enabled = true;
        let p = s.source().unwrap();
        let args: Vec<String> = p
            .args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let joined = args.join(" ");
        for want in [
            "-F /dev/null",
            "-o BatchMode=yes",
            "-o ProxyCommand=none",
            "-o StrictHostKeyChecking=yes",
            "-o ConnectTimeout=10",
            "-o UserKnownHostsFile=/keys/known_hosts",
            "-- gerrit.example.test gerrit stream-events -s ref-updated -s project-created",
        ] {
            assert!(joined.contains(want), "{want} missing in {joined}");
        }
        assert!(!joined.contains("batch-ref-updated"));
        for bad_host in ["-oProxyCommand=x", "a b", ""] {
            s.host = bad_host.into();
            assert!(s.source().is_err(), "{bad_host:?}");
        }
        s.host = "h".into();
        s.settle = Duration::from_secs(SSH_CONNECT_TIMEOUT_SECS);
        assert!(
            s.source().is_err(),
            "settle must exceed the connect timeout"
        );
        s.settle = DEFAULT_SETTLE;
        assert_eq!(s.source().unwrap().settle, DEFAULT_SETTLE);
        s.known_hosts = "relative".into();
        assert!(s.source().is_err());
    }
}
