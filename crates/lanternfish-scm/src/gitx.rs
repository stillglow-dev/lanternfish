//! Git plumbing shared by the advertisement reader and the fetcher (S7).
//!
//! Every command starts from [`lanternfish_core::git::hardened_git`] or
//! [`lanternfish_core::git::git_cmd`]: cleared environment, hooks off,
//! protocol allowlist (https only; `git://` only for a host that opts in
//! with `allow_insecure_git_protocol`, TM-G11), no system or global config.
//! Credentials reach git only through `GIT_CONFIG_COUNT` environment
//! variables scoped to the exact remote URL (design §6.4), never through
//! argv, a URL's userinfo or a mirror's `config`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::cred::Secret;
use crate::error::HostError;

/// Options for every git process this crate starts.
#[derive(Debug, Clone)]
pub struct GitOptions {
    /// Extra `-c key=value` options appended after the hardened config.
    /// Configuration never sets this; tests use it to allow `file://`
    /// fixture remotes (`protocol.file.allow=always`), exactly as the corpus
    /// lane's `MirrorOptions::extra_config` does.
    pub extra_config: Vec<String>,
    /// A private directory for short-lived files (trace2 output, fetch
    /// logs). Created on demand.
    pub scratch: PathBuf,
    /// Wall-clock limit for one `ls-remote`. A remote that accepts and
    /// never answers (or trickles) would otherwise hold a reconcile, its
    /// mirror lease and the store forever.
    pub advertise_timeout: Duration,
    /// Kill a fetch whose `objects/` has not grown for this long.
    pub fetch_stall: Duration,
    /// Kill a fetch after this long in any case.
    pub fetch_deadline: Duration,
    /// HTTP(S) transfers slower than `low_speed_limit` bytes/s for
    /// `low_speed_time` seconds are aborted by git itself.
    pub low_speed_limit: u32,
    pub low_speed_time: u32,
    /// The only CA bundle git trusts for https remotes (a host's
    /// `ca_file`): `-c http.sslCAInfo=<path>`. The environment is cleared,
    /// so `GIT_SSL_CAINFO` cannot carry it.
    pub ca_file: Option<PathBuf>,
    /// Whether plaintext, unauthenticated `git://` remotes are allowed
    /// (`[[host]] allow_insecure_git_protocol`, default `false`; TM-G11).
    /// When false, [`check_url`] refuses `git://` and every command carries
    /// `-c protocol.git.allow=never` after the hardened config (git takes
    /// the last value), so git itself refuses the transport too.
    pub allow_git_protocol: bool,
}

impl GitOptions {
    pub fn new(scratch: impl Into<PathBuf>) -> Self {
        Self {
            extra_config: Vec::new(),
            scratch: scratch.into(),
            advertise_timeout: Duration::from_secs(120),
            fetch_stall: Duration::from_secs(600),
            fetch_deadline: Duration::from_secs(4 * 3600),
            low_speed_limit: 1000,
            low_speed_time: 60,
            ca_file: None,
            allow_git_protocol: false,
        }
    }

    fn common(&self, cmd: &mut Command) {
        if !self.allow_git_protocol {
            cmd.arg("-c").arg("protocol.git.allow=never");
        }
        if let Some(ca) = &self.ca_file {
            let mut c = std::ffi::OsString::from("http.sslCAInfo=");
            c.push(ca);
            cmd.arg("-c").arg(c);
        }
        cmd.env("GIT_HTTP_LOW_SPEED_LIMIT", self.low_speed_limit.to_string())
            .env("GIT_HTTP_LOW_SPEED_TIME", self.low_speed_time.to_string());
    }

    /// Whether `file://` remotes are allowed (tests only).
    pub fn allows_file(&self) -> bool {
        self.extra_config
            .iter()
            .any(|c| c == "protocol.file.allow=always")
    }

    /// A hardened git command with no repository selected.
    pub fn git(&self) -> Command {
        let mut cmd = lanternfish_core::git::hardened_git();
        for c in &self.extra_config {
            cmd.arg("-c").arg(c);
        }
        self.common(&mut cmd);
        cmd
    }

    /// A hardened git command bound to a bare repository.
    pub fn git_in(&self, dir: &Path) -> Command {
        let mut cmd = lanternfish_core::git::git_cmd(dir);
        for c in &self.extra_config {
            cmd.arg("-c").arg(c);
        }
        self.common(&mut cmd);
        cmd
    }

    /// A fresh path under [`GitOptions::scratch`] (the directory is created).
    pub fn scratch_file(&self, stem: &str) -> std::io::Result<PathBuf> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        std::fs::create_dir_all(&self.scratch)?;
        let n = N.fetch_add(1, Ordering::Relaxed);
        Ok(self
            .scratch
            .join(format!("{stem}-{}-{n}", std::process::id())))
    }
}

/// Credentials for one git remote. `Debug` never prints the secret.
#[derive(Debug, Clone, Default)]
pub struct GitCred {
    /// The full `Authorization` header value (`Bearer …` or `Basic …`).
    pub authorization: Option<Secret>,
}

impl GitCred {
    pub fn none() -> Self {
        Self::default()
    }

    /// The environment that configures git for `url`: the header scoped to
    /// exactly that URL, and redirects off so it is never sent elsewhere.
    pub fn env(&self, url: &str) -> Vec<(String, String)> {
        let mut kv: Vec<(String, String)> = vec![("http.followRedirects".into(), "false".into())];
        if let Some(s) = &self.authorization {
            kv.push((
                format!("http.{url}.extraHeader"),
                format!("Authorization: {}", s.expose()),
            ));
        }
        let mut out = vec![("GIT_CONFIG_COUNT".to_string(), kv.len().to_string())];
        for (i, (k, v)) in kv.into_iter().enumerate() {
            out.push((format!("GIT_CONFIG_KEY_{i}"), k));
            out.push((format!("GIT_CONFIG_VALUE_{i}"), v));
        }
        out
    }

    /// `text` with the secret (if any) replaced, for logs and errors.
    pub fn scrub(&self, text: &str) -> String {
        match &self.authorization {
            Some(s) if !s.expose().is_empty() => text.replace(s.expose(), "<redacted>"),
            _ => text.to_string(),
        }
    }
}

/// Validate a remote URL before it reaches git: https only, `git://` when
/// [`GitOptions::allow_git_protocol`] (TM-G11), `file://` when
/// [`GitOptions::allows_file`]; no userinfo, no control
/// characters, nothing that git could parse as an option.
pub fn check_url(url: &str, opts: &GitOptions) -> Result<(), HostError> {
    let bad = |why: &str| {
        Err(HostError::Protocol {
            detail: format!("remote URL rejected: {why}"),
        })
    };
    if url.is_empty() || url.len() > 4096 {
        return bad("empty or too long");
    }
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return bad("control or whitespace characters");
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return bad("not a URL with a scheme");
    };
    if scheme == "git" && !opts.allow_git_protocol {
        return bad(
            "git:// is plaintext and unauthenticated; use https, or set \
             allow_insecure_git_protocol = true on the host",
        );
    }
    let allowed = matches!(scheme, "https" | "git") || (scheme == "file" && opts.allows_file());
    if !allowed {
        return bad("scheme not allowed");
    }
    if scheme != "file" {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.is_empty() {
            return bad("no host");
        }
        if authority.contains('@') {
            return bad("userinfo in URL (credentials go through the environment)");
        }
    }
    Ok(())
}

/// The bucket named in [`HostError::Throttled`] for git transport
/// failures. The reconciler throttles the buckets of the operation it was
/// running (`CodeHost::cost`), whatever this says.
pub const GIT_THROTTLE_BUCKET: &str = "git";

/// R77: why a git command failed, as far as its exit status and stderr
/// tell. Only this fixed vocabulary leaves the fetcher: git's stderr names
/// refs (`couldn't find remote ref refs/heads/<name>`, `cannot lock ref
/// '<name>'`) and carries the server's own free text (`remote:` lines),
/// and the error detail reaches the `reconcile_failed` log,
/// `schedule.last_error` and the startup reports, which carry no ref name
/// (the R43 rule, `reconcile.rs`). The stderr itself is dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GitFailure {
    /// A ref asked for is not on the remote (deleted after the
    /// advertisement, for one). Hidden and never-existing refs alike.
    MissingRemoteRef,
    /// The remote refused the credential or access, or has no such
    /// repository (git cannot tell them apart over most transports).
    Auth,
    /// The remote could not be reached, or the connection broke: DNS,
    /// connect, TLS, an HTTP 5xx, a hang-up mid-transfer.
    Network,
    /// git's own time limit (a connect timeout, a transfer too slow).
    Timeout,
    /// The local mirror refused: a ref lock, a full disk, permissions.
    Local,
    /// The remote's answer did not parse or broke the protocol.
    Protocol,
    /// None of the above.
    Other,
}

impl GitFailure {
    /// The fixed text for the kind (no quotes or `refs/`, so the R53
    /// scrub of the ref-format log keeps it whole).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MissingRemoteRef => "a requested ref is not on the remote",
            Self::Auth => "the remote refused access or has no such repository",
            Self::Network => "the remote could not be reached or the connection broke",
            Self::Timeout => "the transfer timed out",
            Self::Local => "the local mirror refused the change (lock, disk or permissions)",
            Self::Protocol => "the remote sent a malformed or unexpected answer",
            Self::Other => "git failed for another reason",
        }
    }

    /// Classify git's stderr. Lines the server wrote (`remote: ...`) and
    /// the server's part of a `remote error:` line are skipped, so the
    /// server does not choose the kind. Case-insensitive substring tests
    /// over git's own messages; the first kind in this order wins.
    pub fn classify(stderr: &str) -> Self {
        let own = own_lines(stderr).to_ascii_lowercase();
        let any = |pats: &[&str]| pats.iter().any(|p| own.contains(p));
        if any(&["couldn't find remote ref", "no such remote ref"]) {
            Self::MissingRemoteRef
        } else if any(&[
            "operation timed out",
            "operation too slow",
            "connection timed out",
        ]) {
            Self::Timeout
        } else if any(&[
            "authentication failed",
            "could not read username",
            "could not read password",
            "terminal prompts disabled",
            "returned error: 401",
            "returned error: 403",
            "returned error: 404",
            "access denied",
            "not found",
            "does not appear to be a git repository",
        ]) {
            Self::Auth
        } else if any(&[
            // Git's specific protocol phrases come before the broad
            // network ones (R77 review LOW 6): a server's bytes quoted
            // after them (`bad line length character: <xxxx>`) cannot
            // flip the kind.
            "protocol error",
            "bad line length",
            "expected flush",
            "invalid packet",
            "bad pack",
            "pack has bad object",
            "did not send all necessary objects",
        ]) {
            Self::Protocol
        } else if any(&[
            "could not resolve host",
            "failed to connect",
            "unable to connect",
            "connection refused",
            "connection reset",
            "unable to access",
            "certificate",
            "returned error: 5",
            "rpc failed",
            "early eof",
            "hung up unexpectedly",
            "unexpected disconnect",
            "could not read from remote repository",
        ]) || has_word(&own, &["ssl", "tls", "openssl", "gnutls", "schannel"])
        {
            Self::Network
        } else if any(&[
            "cannot lock ref",
            "unable to create",
            ".lock",
            "no space left",
            "disk quota",
            "read-only file system",
            "unable to write",
            "permission denied",
        ]) {
            Self::Local
        } else if any(&["index-pack failed", "unexpected"]) {
            Self::Protocol
        } else {
            Self::Other
        }
    }
}

impl std::fmt::Display for GitFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Whether `text` holds one of `words` as a whole word (split at every
/// byte that is not a letter or digit: `ssl_connect`, `gnutls_handshake()`
/// match; `settlsx` does not).
fn has_word(text: &str, words: &[&str]) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|w| words.contains(&w))
}

/// git's own words in `stderr`: `remote:` lines dropped, a `remote
/// error:` line cut where the server's text starts, and every word that
/// holds `refs/` or is quoted dropped (git quotes the names it reports),
/// so neither the server nor a ref's name picks the kind.
fn own_lines(stderr: &str) -> String {
    stderr
        .lines()
        .filter(|l| !l.trim_start().starts_with("remote:"))
        .map(|l| {
            let l = match l.find("remote error:") {
                Some(i) => &l[..i],
                None => l,
            };
            l.split_whitespace()
                .filter(|w| !(w.contains("refs/") || quoted(w)))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A word that opens or closes a quotation (`'name'`, `"name":`), not
/// one with an inner apostrophe (`couldn't`).
fn quoted(w: &str) -> bool {
    let q = |c: char| matches!(c, '\'' | '"' | '`');
    let w = w.trim_end_matches([':', ',', '.', ';', ')']);
    w.starts_with(q) || w.ends_with(q)
}

/// A process's exit, as fixed text: `exit 128`, or `signal`.
pub(crate) fn exit_text(status: std::process::ExitStatus) -> String {
    match status.code() {
        Some(c) => format!("exit {c}"),
        None => "signal".into(),
    }
}

/// The fixed detail for a failed git command (R77): the command, its exit
/// and the classified kind. Never git's text.
pub(crate) fn failure_detail(op: &str, exit: &str, kind: GitFailure) -> String {
    format!("{op} failed ({exit}): {kind}")
}

/// Classify a failed git transport command from its exit and (already
/// captured) stderr: an HTTP 429 in git's own lines is
/// [`HostError::Throttled`] (git does not expose `Retry-After`), anything
/// else [`HostError::Transient`] with the fixed detail of
/// [`failure_detail`]. R77: the stderr never reaches the detail, so neither
/// a ref name, the server's text nor a credential does.
pub(crate) fn git_failure(op: &str, exit: &str, stderr: &str) -> HostError {
    if own_lines(stderr).contains("returned error: 429") {
        return HostError::Throttled {
            retry_after: None,
            bucket: crate::error::BucketId(GIT_THROTTLE_BUCKET.into()),
        };
    }
    HostError::Transient {
        detail: failure_detail(op, exit, GitFailure::classify(stderr)),
    }
}

/// SIGKILL the process group a child leads (it was spawned with
/// `process_group(0)`), then reap the child. The signal goes through
/// `kill(2)` directly: no `kill` binary is looked up on `PATH` (TM-G9).
pub(crate) fn kill_group(child: &mut std::process::Child) {
    let _ = signal_group(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

/// `kill(-pgid, SIGKILL)` for the group `pid` leads. Refuses a pid that is
/// 0 or does not fit `pid_t` (`kill(0)` would signal the caller's own group
/// and `kill(-1)` every process it may signal). `true` if delivered.
pub fn signal_group(pid: u32) -> bool {
    let Ok(pgid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pgid <= 1 {
        return false;
    }
    // SAFETY: kill(2) takes plain integers and touches no memory; the
    // target is the negated, range-checked group id (> 1).
    #[allow(unsafe_code)]
    let r = unsafe { libc::kill(-pgid, libc::SIGKILL) };
    r == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    fn opts() -> GitOptions {
        GitOptions::new("/nonexistent")
    }

    /// A host's `ca_file` reaches every git command as `http.sslCAInfo`,
    /// before the subcommand; without one, nothing is added.
    #[test]
    fn ca_file_is_passed_as_config() {
        let args = |o: &GitOptions| -> Vec<String> {
            o.git_in(Path::new("/nonexistent"))
                .arg("ls-remote")
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };
        assert!(!args(&opts()).iter().any(|a| a.contains("sslCAInfo")));
        let mut o = opts();
        o.ca_file = Some(PathBuf::from("/etc/lf/ca.pem"));
        let a = args(&o);
        let at = a
            .iter()
            .position(|x| x == "http.sslCAInfo=/etc/lf/ca.pem")
            .expect("sslCAInfo set");
        assert_eq!(a[at - 1], "-c");
        assert!(at < a.iter().position(|x| x == "ls-remote").unwrap());
    }

    /// R77: git's own messages map to their kind; the server's lines and
    /// quoted names never choose it; the detail holds no stderr.
    #[test]
    fn git_failures_are_classified_without_their_text() {
        use GitFailure as F;
        for (stderr, want) in [
            (
                "fatal: couldn't find remote ref refs/heads/hidden-secret",
                F::MissingRemoteRef,
            ),
            (
                "fatal: Authentication failed for 'https://h.example.test/a.git/'",
                F::Auth,
            ),
            (
                "fatal: unable to access 'https://h.example.test/a.git/': The requested URL returned error: 403",
                F::Auth,
            ),
            (
                "remote: Repository not found.\nfatal: repository 'https://h.example.test/a.git/' not found",
                F::Auth,
            ),
            (
                "fatal: unable to access 'https://h.example.test/': Could not resolve host: h.example.test",
                F::Network,
            ),
            (
                "fatal: unable to connect to h:\nh[0: 127.0.0.1]: errno=Connection refused",
                F::Network,
            ),
            (
                "error: RPC failed; curl 56 Recv failure\nfatal: early EOF",
                F::Network,
            ),
            (
                "fatal: unable to access 'https://h/': Operation too slow. Less than 1000 bytes/sec",
                F::Timeout,
            ),
            (
                "error: cannot lock ref 'refs/heads/x': Unable to create '/m/refs/heads/x.lock': File exists.",
                F::Local,
            ),
            ("fatal: protocol error: bad line length 1234", F::Protocol),
            ("fatal: something new", F::Other),
            ("", F::Other),
            // The server's lines and its `remote error:` text are skipped.
            (
                "remote: couldn't find remote ref x\nfatal: protocol error: bad line length",
                F::Protocol,
            ),
            ("fatal: remote error: couldn't find remote ref x", F::Other),
            // A quoted name does not choose the kind.
            (
                "error: unable to write 'refs/heads/connection-refused'",
                F::Local,
            ),
            ("fatal: bad thing 'ssl-not-found'", F::Other),
            // R77 review LOW 2: an unquoted full name (git prints them:
            // `couldn't find remote ref refs/heads/<n>`, `bad object
            // refs/heads/<n>`) does not choose the kind; without the
            // `refs/` filter this reads Network.
            ("error: unable to write refs/heads/ssl-fix", F::Local),
            ("fatal: bad object refs/heads/tls-x", F::Other),
            // LOW 6: whole words only, and the specific protocol phrases
            // first, so a server's quoted bytes cannot flip the kind.
            ("fatal: bad thing settlsx", F::Other),
            (
                "fatal: SSL certificate problem: unable to get issuer",
                F::Network,
            ),
            (
                "error: gnutls_handshake() failed: decryption failed",
                F::Network,
            ),
            (
                "fatal: protocol error: bad line length character: ssl ",
                F::Protocol,
            ),
            (
                "error: unexpected disconnect while reading sideband packet",
                F::Network,
            ),
        ] {
            assert_eq!(GitFailure::classify(stderr), want, "{stderr:?}");
            let e = git_failure("git fetch", "exit 128", stderr);
            let HostError::Transient { detail } = &e else {
                panic!("{e:?}");
            };
            assert_eq!(detail, &format!("git fetch failed (exit 128): {want}"));
        }
    }

    #[test]
    fn url_checks() {
        let o = opts();
        assert!(check_url("https://git.example.test/a/b.git", &o).is_ok());
        // TM-G11: git:// only with the host's opt-in.
        assert!(check_url("git://git.example.test/a.git", &o).is_err());
        let mut g = opts();
        g.allow_git_protocol = true;
        assert!(check_url("git://git.example.test/a.git", &g).is_ok());
        for bad in [
            "https://user:pw@git.example.test/a.git",
            "https://tok@git.example.test/a.git",
            "ssh://git.example.test/a.git",
            "ext::sh -c touch% /tmp/x",
            "file:///tmp/a.git",
            "-uhttps://x",
            "https:///a.git",
            "https://git.example.test/a b.git",
            "https://git.example.test/a\n.git",
            "/tmp/a.git",
        ] {
            assert!(check_url(bad, &o).is_err(), "{bad}");
        }
        let mut t = opts();
        t.extra_config.push("protocol.file.allow=always".into());
        assert!(check_url("file:///tmp/a.git", &t).is_ok());
    }

    #[test]
    fn credentials_only_in_env_scoped_to_url() {
        let c = GitCred {
            authorization: Some(Secret::for_test("Bearer s3cr3t")),
        };
        let env = c.env("https://h.example.test/a.git");
        let keys: Vec<_> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
        assert!(keys.contains(&"GIT_CONFIG_COUNT=2".to_string()));
        assert!(keys.contains(&"GIT_CONFIG_VALUE_0=false".to_string()));
        assert!(keys.contains(
            &"GIT_CONFIG_KEY_1=http.https://h.example.test/a.git.extraHeader".to_string()
        ));
        assert!(keys.contains(&"GIT_CONFIG_VALUE_1=Authorization: Bearer s3cr3t".to_string()));
        assert_eq!(
            c.scrub("fatal: header Bearer s3cr3t rejected"),
            "fatal: header <redacted> rejected"
        );
        assert!(!format!("{c:?}").contains("s3cr3t"));
        // The command itself never carries it.
        let cmd = opts().git();
        assert!(
            !cmd.get_args()
                .any(|a| a.to_string_lossy().contains("s3cr3t"))
        );
    }

    /// TM-G11, second layer: without the opt-in every command carries
    /// `protocol.git.allow=never` after the hardened config's `always`, and
    /// git itself refuses the transport (last value wins), even for a URL
    /// that never went through [`check_url`]. With the opt-in it does not.
    #[test]
    fn git_protocol_is_refused_by_git_without_opt_in() {
        let args = |o: &GitOptions| -> Vec<String> {
            o.git()
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };
        let a = args(&opts());
        let always = a.iter().position(|x| x == "protocol.git.allow=always");
        let never = a
            .iter()
            .position(|x| x == "protocol.git.allow=never")
            .expect("never set");
        assert!(always.is_none_or(|i| i < never));
        let mut on = opts();
        on.allow_git_protocol = true;
        assert!(!args(&on).iter().any(|x| x == "protocol.git.allow=never"));

        // Live: a closed localhost port, so nothing is ever transferred.
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let url = format!("git://127.0.0.1:{port}/x.git");
        let run = |o: &GitOptions| {
            let out = o
                .git()
                .args(["ls-remote", "--", &url])
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output()
                .unwrap();
            assert!(!out.status.success());
            String::from_utf8_lossy(&out.stderr).into_owned()
        };
        let refused = run(&opts());
        assert!(refused.contains("transport 'git' not allowed"), "{refused}");
        let tried = run(&on);
        assert!(!tried.contains("not allowed"), "{tried}");
    }

    /// `kill_group` never signals pid 0, 1 or a pid outside `pid_t`.
    #[test]
    fn signal_group_refuses_unsafe_pids() {
        assert!(!signal_group(0));
        assert!(!signal_group(1));
        assert!(!signal_group(u32::MAX));
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        assert!(signal_group(child.id()));
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
    }
}
