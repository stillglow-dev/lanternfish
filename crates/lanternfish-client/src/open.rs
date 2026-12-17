//! `lfrg open`: the web UI in the user's own browser, signed in. `lfrg`
//! signs in to the server itself, over its pinned connection, and serves
//! the UI on a per-run name under `.localhost` on a loopback port, to the
//! user's own programs only.

pub mod peer;
pub mod serve;
pub mod session;

/// `s` escaped for HTML text and attribute values.
pub(crate) fn html_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&#39;"),
            c => o.push(c),
        }
    }
    o
}

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::Parser;

use crate::escape::Escaper;
use crate::{EXIT_ERROR, Sys};
use peer::PeerLookup;
use serve::{Clock, Ended, Notice, Options, Serve, SystemClock};
use session::{Env, Session, StartError};

/// The browser is started with this program, with no arguments: the
/// start link goes on its standard input, never on a command line.
pub const OSASCRIPT: &str = "/usr/bin/osascript";
/// How long the launcher may take.
const LAUNCH_TIME: Duration = Duration::from_secs(10);

/// A program to run: its path, its arguments and its standard input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    /// The program's absolute path.
    pub program: String,
    /// Its arguments (none, for the browser).
    pub args: Vec<String>,
    /// What it reads on standard input.
    pub stdin: Vec<u8>,
}

/// Runs a [`Launch`]; `Err` carries a short reason.
pub type Launcher = Box<dyn FnMut(&Launch) -> Result<(), String> + Send>;

/// Called once the listener is bound: the page's host (`name:port`) and
/// port.
pub type Ready = Box<dyn FnOnce(&str, u16) + Send>;

/// What `lfrg open` takes from its surroundings; the real ones in
/// [`Hooks::real`], others in tests.
pub struct Hooks {
    /// The operating system (`std::env::consts::OS`).
    pub os: &'static str,
    /// The real and effective uid.
    pub uids: (u32, u32),
    /// The peer lookup (`None`: there is none on this system).
    pub peer: Option<Arc<dyn PeerLookup>>,
    /// Starts the browser.
    pub launcher: Launcher,
    /// Clocks.
    pub clock: Arc<dyn Clock>,
    /// One exchange with the server at most this long.
    pub timeout: Duration,
    /// Catch SIGINT, SIGTERM and SIGHUP.
    pub signals: bool,
    /// Setting it ends `lfrg open` as a signal would.
    pub stop: Arc<AtomicBool>,
    /// Told the address once it is bound.
    pub ready: Option<Ready>,
}

impl std::fmt::Debug for Hooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hooks")
            .field("os", &self.os)
            .field("uids", &self.uids)
            .finish_non_exhaustive()
    }
}

impl Hooks {
    /// This process and system.
    pub fn real() -> Hooks {
        // SAFETY: getuid(2) and geteuid(2) take no arguments and cannot
        // fail.
        #[allow(unsafe_code)]
        let uids = unsafe { (libc::getuid(), libc::geteuid()) };
        Hooks {
            os: std::env::consts::OS,
            uids,
            peer: peer::system().map(Arc::from),
            launcher: Box::new(run_launch),
            clock: Arc::new(SystemClock),
            timeout: Duration::from_secs(150),
            signals: true,
            stop: Arc::new(AtomicBool::new(false)),
            ready: None,
        }
    }
}

/// Run `l` with no shell, its input on stdin, its output discarded; wait
/// at most 10 s.
fn run_launch(l: &Launch) -> Result<(), String> {
    use std::process::{Command, Stdio};
    let mut child = Command::new(&l.program)
        .args(&l.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    if let Some(mut i) = child.stdin.take() {
        let _ = i.write_all(&l.stdin);
    }
    let until = Instant::now() + LAUNCH_TIME;
    loop {
        match child.try_wait() {
            Ok(Some(s)) if s.success() => return Ok(()),
            Ok(Some(s)) => return Err(s.to_string()),
            Ok(None) if Instant::now() >= until => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("no answer within 10 seconds".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// Set by the signal handler.
static SIGNALLED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    SIGNALLED.store(true, Ordering::SeqCst);
}

/// Catch SIGINT, SIGTERM and SIGHUP: the handler only sets a flag.
fn catch_signals() {
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: a zeroed sigaction is valid; the handler only stores to
        // an atomic, which is async-signal-safe; the pointers passed are
        // valid for the call.
        #[allow(unsafe_code)]
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
}

/// One terminal line.
fn line(sys: &mut dyn Sys, s: &str) {
    let _ = writeln!(sys.err(), "lfrg open: {s}");
}

/// The server's address for a refusal that names it: `client.toml`'s, if
/// it can be read.
fn server_for_text(env: &Env) -> String {
    crate::auth::load_config(env)
        .ok()
        .and_then(|c| crate::server_url(env, None, &c).ok())
        .unwrap_or_else(|| "the server's address".into())
}

/// The refusal for a start error.
fn refusal(e: &StartError, server: &str) -> String {
    match e {
        StartError::Setup(t) => t.clone(),
        StartError::Unpinned(s) => format!(
            "client.toml names {s} without a pinned certificate; lfrg open works only with a server set up by lfrg setup or by a lanternfish quick start that serves https (for an older quick start, run its up command once). Open {s}/ in your browser instead."
        ),
        StartError::Token(st) => format!(
            "the server refused the token ({st}). For a lanternfish quick start: lanternfish-quickstart start rewrites lfrg's files. For a team server: ask your operator for a new lfrg setup line."
        ),
        StartError::Pin(t) => t.clone(),
        StartError::Oidc => format!(
            "{server} signs browsers in through your identity provider, which lfrg open does not do; open {server}/ in your browser and sign in there."
        ),
        StartError::Host(st) => format!(
            "{server} does not serve its pages under this address (it answered {st}); lfrg open needs client.toml's server to be the server's public address."
        ),
        StartError::Unavailable => {
            "the server cannot check sign-ins right now (503); try again shortly.".into()
        }
        StartError::Upstream(st) => format!(
            "the server's sign-in page is not one this lfrg knows ({st}); use the lfrg from the same release as the server, or open {server}/ in your browser."
        ),
        StartError::Unreachable(why) => format!("cannot reach {server} ({why})."),
    }
}

/// `lfrg open …` on this system.
pub fn run(argv: Vec<String>, sys: &mut dyn Sys, esc: &Escaper) -> i32 {
    run_with(argv, sys, esc, Hooks::real())
}

/// `lfrg open …` with `hooks`.
pub fn run_with(argv: Vec<String>, sys: &mut dyn Sys, esc: &Escaper, mut hooks: Hooks) -> i32 {
    let mut a = argv;
    a.remove(1);
    a[0] = "lfrg open".into();
    let cli = match crate::cli::OpenCli::try_parse_from(&a) {
        Ok(c) => c,
        Err(e) => {
            let code = if e.use_stderr() { EXIT_ERROR } else { 0 };
            let text = e.render().to_string();
            if code == 0 {
                let _ = write!(sys.out(), "{text}");
            } else {
                let _ = write!(sys.err(), "{text}");
            }
            return code;
        }
    };
    let env = Env::of(sys);
    let refuse = |sys: &mut dyn Sys, text: &str| {
        line(sys, &esc.text(text));
        EXIT_ERROR
    };
    // 1. Platform and user.
    if hooks.os != "macos" {
        let s = server_for_text(&env);
        let what = if hooks.os == "linux" {
            "on Linux yet"
        } else {
            "on this system yet"
        };
        return refuse(
            sys,
            &format!("not available {what}; open {s}/ in your browser instead."),
        );
    }
    if ["SSH_CONNECTION", "SSH_TTY"]
        .iter()
        .any(|k| sys.var(k).is_some_and(|v| !v.is_empty()))
    {
        let s = server_for_text(&env);
        return refuse(
            sys,
            &format!(
                "this is an SSH session, so the page would be served on this computer's loopback, which a browser on your own computer cannot reach. Run lfrg open on the computer you browse from, or open {s}/ in your browser."
            ),
        );
    }
    if hooks.uids.1 == 0 || hooks.uids.0 != hooks.uids.1 {
        return refuse(
            sys,
            "refusing to run as root or setuid; run it as yourself.",
        );
    }
    // 2-4. Config, token, sign-in.
    let session = match Session::new(env, hooks.timeout) {
        Ok(s) => s,
        Err(e) => return refuse(sys, &refusal(&e, "")),
    };
    let server = session.server().to_string();
    let principal = match session.whoami() {
        Ok(p) => p,
        Err(e) => return refuse(sys, &refusal(&e, &server)),
    };
    if let Err(e) = session.sign_in() {
        return refuse(sys, &refusal(&e, &server));
    }
    let session = Arc::new(session);
    // 5. The peer check must find this process's own connections.
    let peer_ok = hooks
        .peer
        .as_ref()
        .is_some_and(|p| peer::self_test(p.as_ref()).is_ok());
    let Some(peer) = hooks.peer.clone().filter(|_| peer_ok) else {
        session.sign_out();
        return refuse(
            sys,
            &format!(
                "cannot tell which user's program connects to a local port on this system, so it does not start; open {server}/ in your browser instead."
            ),
        );
    };
    // 6-7. Bind; the name and secrets.
    let notices: Arc<Mutex<Vec<Notice>>> = Arc::new(Mutex::new(Vec::new()));
    let n2 = notices.clone();
    let serve = match Serve::bind(Options {
        server: server.clone(),
        clock: hooks.clock.clone(),
        peer,
        upstream: session.clone(),
        notice: Arc::new(move |n| n2.lock().expect("notice lock").push(n)),
    }) {
        Ok(s) => s,
        Err(e) => {
            session.sign_out();
            return refuse(sys, &format!("cannot listen on the loopback address: {e}."));
        }
    };
    if hooks.signals {
        SIGNALLED.store(false, Ordering::SeqCst);
        catch_signals();
    }
    let page = serve.page_url();
    let start = serve.start_url();
    let host = format!("{}:{}", serve.name(), serve.port());
    let port = serve.port();
    // 8-9. Launch with no URL in any argv, then say so.
    let who = principal.unwrap_or_else(|| "(unnamed)".into());
    line(
        sys,
        &format!(
            "signed in to {} as {} (certificate {}, pinned)",
            esc.text(&server),
            esc.text(&who),
            esc.text(session.pin())
        ),
    );
    let launched = if cli.no_browser {
        false
    } else {
        let l = Launch {
            program: OSASCRIPT.into(),
            args: Vec::new(),
            stdin: format!("open location \"{start}\"\n").into_bytes(),
        };
        match (hooks.launcher)(&l) {
            Ok(()) => true,
            Err(why) => {
                line(
                    sys,
                    &format!(
                        "could not start the browser (osascript: {}).",
                        esc.text(&why)
                    ),
                );
                false
            }
        }
    };
    if launched {
        line(sys, &format!("opening {page} in your browser"));
        let _ = writeln!(
            sys.err(),
            "           Keep this running while you use the page; Ctrl-C ends it.\n           Only that browser is signed in: to reopen the page there, use the address above;\n           for another browser, run lfrg open again."
        );
    } else {
        // The printed link works once: no "use the address above" here.
        line(
            sys,
            "open this address in a browser on this computer within 2 minutes; it works once:",
        );
        let _ = writeln!(sys.err(), "  {start}");
    }
    let stopper = serve.stopper();
    let (tx, done) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(serve.run());
    });
    if let Some(r) = hooks.ready.take() {
        r(&host, port);
    }
    let mut last_refused: Option<Instant> = None;
    let ended = loop {
        if SIGNALLED.load(Ordering::SeqCst) && hooks.signals || hooks.stop.load(Ordering::SeqCst) {
            stopper.store(true, Ordering::SeqCst);
        }
        for n in std::mem::take(&mut *notices.lock().expect("notice lock")) {
            match n {
                Notice::Refused => {
                    if last_refused.is_none_or(|t| t.elapsed() >= Duration::from_secs(60)) {
                        last_refused = Some(Instant::now());
                        line(
                            sys,
                            "refused a connection from a program of another user, or one lfrg cannot identify (a proxy run by another account is refused too).",
                        );
                    }
                }
                Notice::Reuse => line(
                    sys,
                    "the start link was used a second time and refused. If your browser is not signed in, another program used the link first: end this lfrg open now (Ctrl-C).",
                ),
            }
        }
        match done.recv_timeout(Duration::from_millis(100)) {
            Ok(e) => break e,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => break Ended::Stopped,
        }
    };
    session.sign_out();
    let head = if ended == Ended::SignedOut {
        "signed out in the browser; ended"
    } else {
        "ended"
    };
    line(
        sys,
        &format!(
            "{head} (signed out of the server). Close its browser tabs: the address no longer belongs to lanternfish, and another program could answer it."
        ),
    );
    0
}
