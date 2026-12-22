//! The loopback listener of `lfrg open`: it serves the web UI to the
//! user's own browser and passes each page whole or not at all.
//!
//! Every connection goes through, in order:
//! 1. the peer check: the other end must be a socket held by a process of
//!    the user's own account ([`super::peer`]), and the connection must
//!    still stand after that check, or it is closed before a byte is read;
//! 2. the protocol: a TLS ClientHello or an HTTP/2 preface is closed with
//!    nothing written;
//! 3. the request's bounds (16 KiB of head, 64 headers, HTTP/1.x, no
//!    `Transfer-Encoding` or `Upgrade`, an origin-form target);
//! 4. the exact `Host`: the per-run name and port;
//! 5. the browser's cookie, given only in exchange for the one-time start
//!    link (`GET /.lfrg/start?code=…`);
//! 6. the routes the UI has, and the server's own fetch-metadata and
//!    `Origin` rules, applied here because `lfrg` rewrites both;
//! 7. the upstream ([`Upstream`]): only listed request headers go to the
//!    server, only listed answer headers come back, never a cookie of the
//!    server's.
//!
//! One request per connection. Nothing is written to the browser before
//! the whole answer is in hand; `lfrg`'s own answers are fixed pages.

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

use super::peer::{PeerLookup, Verdict, no_ipv6};
use crate::transport::Reply;

/// The browser cookie's name.
pub const COOKIE: &str = "lfrg_open";
/// The start link's path.
pub const START_PATH: &str = "/.lfrg/start";
/// How long a start link works.
pub const CODE_LIFE: Duration = Duration::from_secs(120);
/// Most bytes of a request line and headers.
pub const MAX_HEAD: usize = 16 << 10;
/// Most headers of a request.
pub const MAX_HEADERS: usize = 64;
/// Most bytes of a `POST /logout` body (the server's form limit).
pub const MAX_FORM: usize = 8 << 10;
/// Connections served at once.
pub const MAX_CONNS: usize = 32;
/// The time a request may take to arrive.
const READ_TIME: Duration = Duration::from_secs(10);
/// How long finishing requests may take at the end.
const DRAIN_TIME: Duration = Duration::from_secs(5);
/// How long the end waits, in all, for answers already being written.
const WRITE_END: Duration = Duration::from_secs(30);
/// How long, in all, a connection takes what the browser still sends
/// after its answer.
const LINGER: Duration = Duration::from_secs(2);
/// A request header copied to the server is at most this long.
const MAX_COPIED: usize = 1024;
/// Binding a port free on both loopback addresses is tried this often.
const BIND_TRIES: usize = 8;

/// The UI's page paths: `GET` and `HEAD` with any query are passed.
pub const PAGES: &[&str] = &[
    "/", "/search", "/file", "/repos", "/tree", "/compare", "/symbol", "/find", "/explain",
    "/commits", "/commit", "/history", "/blame",
];

/// The policy of `lfrg`'s own pages, and of a passed answer that has none.
pub const CSP: &str =
    "default-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// Clocks: the monotonic one and the wall clock. A start link must be
/// young by both (the monotonic clock does not count sleep).
pub trait Clock: Send + Sync + std::fmt::Debug {
    /// Monotonic now.
    fn mono(&self) -> Instant;
    /// Wall-clock now.
    fn wall(&self) -> SystemTime;
}

/// The system's clocks.
#[derive(Debug)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn mono(&self) -> Instant {
        Instant::now()
    }
    fn wall(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// Why the upstream passed no answer. Each has its own page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fail {
    /// The server could not be reached; one word from [`REASONS`].
    Unreachable(&'static str),
    /// Another certificate than the pinned one.
    Pin,
    /// The token was refused.
    Token,
    /// `client.toml` changed since the start.
    Config,
    /// The answer is larger than `lfrg` passes.
    Large,
    /// No whole answer in time.
    Timeout,
    /// The answer could not be passed on; one word from [`REASONS`].
    Upstream(&'static str),
}

/// The words a page may give as its reason.
pub const REASONS: &[&str] = &[
    "connection refused",
    "cut off",
    "timed out",
    "TLS",
    "redirect outside this page",
    "malformed",
];

/// One request for the server: method, origin-form target, the headers
/// `lfrg` copies from the browser, and the body of a `POST`.
#[derive(Debug, Clone)]
pub struct Forward {
    /// `GET`, `HEAD` or `POST`.
    pub method: String,
    /// Path and query, as the browser sent them.
    pub target: String,
    /// Copied headers (lowercase names). The upstream adds its own
    /// cookie, `Origin` and `User-Agent`.
    pub headers: Vec<(&'static str, String)>,
    /// The body (`POST /logout` only).
    pub body: Option<Vec<u8>>,
}

/// Where pages come from: the server, through `lfrg`'s own session.
pub trait Upstream: Send + Sync + std::fmt::Debug {
    /// Send `f` and return the whole, checked answer.
    fn forward(&self, f: &Forward) -> Result<Reply, Fail>;
}

/// What the listener reports on the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice {
    /// A connection from a program that is not the user's (at most once a
    /// minute).
    Refused,
    /// A start link used a second time.
    Reuse,
}

/// How serving ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// The stop flag was set (a signal).
    Stopped,
    /// The browser signed out.
    SignedOut,
}

/// What the listener needs.
#[derive(Clone)]
pub struct Options {
    /// The server's URL, as `client.toml` names it (shown in pages).
    pub server: String,
    /// Clocks.
    pub clock: Arc<dyn Clock>,
    /// The peer lookup.
    pub peer: Arc<dyn PeerLookup>,
    /// The upstream.
    pub upstream: Arc<dyn Upstream>,
    /// Terminal notices.
    pub notice: Arc<dyn Fn(Notice) + Send + Sync>,
}

impl std::fmt::Debug for Options {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Options")
            .field("server", &self.server)
            .finish_non_exhaustive()
    }
}

struct Code {
    value: String,
    mono: Instant,
    wall: SystemTime,
}

struct Shared {
    opts: Options,
    /// `lf-<16 base32>.localhost`.
    name: String,
    port: u16,
    /// `<name>:<port>`: the only `Host`.
    host: String,
    /// `http://<name>:<port>`: the only `Origin` of a `POST`.
    origin: String,
    cookie: String,
    code: Mutex<Option<Code>>,
    spent: Mutex<Option<String>>,
    stop: Arc<AtomicBool>,
    signed_out: AtomicBool,
    last_refused: Mutex<Option<Instant>>,
    active: Mutex<usize>,
    /// Connections writing their answer.
    writing: AtomicUsize,
    idle: Condvar,
}

/// A bound listener, ready to serve.
pub struct Serve {
    shared: Arc<Shared>,
    listeners: Vec<TcpListener>,
}

impl std::fmt::Debug for Serve {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Serve")
            .field("port", &self.shared.port)
            .finish_non_exhaustive()
    }
}

/// `n` random bytes.
fn random(n: usize) -> Vec<u8> {
    use rand::RngCore;
    let mut b = vec![0u8; n];
    rand::rng().fill_bytes(&mut b);
    b
}

/// 80 random bits as 16 lowercase base32 characters (RFC 4648 alphabet).
fn base32_80() -> String {
    const A: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let b = random(10);
    let mut bits: u128 = 0;
    for x in &b {
        bits = (bits << 8) | u128::from(*x);
    }
    (0..16)
        .rev()
        .map(|i| A[((bits >> (i * 5)) & 31) as usize] as char)
        .collect()
}

/// Equal, in time that depends on the lengths only.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl Serve {
    /// Bind `127.0.0.1:P` and, where there is IPv6, `[::1]:P`, for a port P
    /// the system picks (without `SO_REUSEADDR` or `SO_REUSEPORT`), and make
    /// the name, the start code and the cookie.
    pub fn bind(opts: Options) -> Result<Serve, String> {
        let listeners = bind_both()?;
        let port = listeners[0].local_addr().map_err(|e| e.to_string())?.port();
        let name = format!("lf-{}.localhost", base32_80());
        let host = format!("{name}:{port}");
        let now = (opts.clock.mono(), opts.clock.wall());
        let shared = Shared {
            origin: format!("http://{host}"),
            host,
            name,
            port,
            cookie: crate::auth::b64url(&random(32)),
            code: Mutex::new(Some(Code {
                value: crate::auth::b64url(&random(32)),
                mono: now.0,
                wall: now.1,
            })),
            spent: Mutex::new(None),
            stop: Arc::new(AtomicBool::new(false)),
            signed_out: AtomicBool::new(false),
            last_refused: Mutex::new(None),
            active: Mutex::new(0),
            writing: AtomicUsize::new(0),
            idle: Condvar::new(),
            opts,
        };
        Ok(Serve {
            shared: Arc::new(shared),
            listeners,
        })
    }

    /// The port.
    pub fn port(&self) -> u16 {
        self.shared.port
    }

    /// The per-run name (`lf-….localhost`).
    pub fn name(&self) -> &str {
        &self.shared.name
    }

    /// The addresses held.
    pub fn addrs(&self) -> Vec<SocketAddr> {
        self.listeners
            .iter()
            .filter_map(|l| l.local_addr().ok())
            .collect()
    }

    /// `http://<name>:<port>/`.
    pub fn page_url(&self) -> String {
        format!("{}/", self.shared.origin)
    }

    /// The one-time start link.
    pub fn start_url(&self) -> String {
        let code = self.shared.code.lock().expect("code lock");
        let value = code.as_ref().map(|c| c.value.as_str()).unwrap_or("");
        format!("{}{START_PATH}?code={value}", self.shared.origin)
    }

    /// Setting this flag ends [`Serve::run`].
    pub fn stopper(&self) -> Arc<AtomicBool> {
        self.shared.stop.clone()
    }

    /// Serve until the stop flag is set or the browser signs out; then
    /// stop accepting and let requests in flight finish (at most 5 s). An
    /// answer already being written is finished (at most 30 s in all).
    pub fn run(self) -> Ended {
        for l in &self.listeners {
            let _ = l.set_nonblocking(true);
        }
        let sh = self.shared.clone();
        while !sh.stop.load(Ordering::SeqCst) {
            {
                let mut n = sh.active.lock().expect("active lock");
                while *n >= MAX_CONNS && !sh.stop.load(Ordering::SeqCst) {
                    n = sh
                        .idle
                        .wait_timeout(n, Duration::from_millis(50))
                        .expect("active lock")
                        .0;
                }
            }
            let mut got = false;
            for l in &self.listeners {
                if let Ok((s, _)) = l.accept() {
                    got = true;
                    *sh.active.lock().expect("active lock") += 1;
                    let sh = sh.clone();
                    std::thread::spawn(move || {
                        connection(&sh, s);
                        *sh.active.lock().expect("active lock") -= 1;
                        sh.idle.notify_all();
                    });
                }
            }
            if !got {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        drop(self.listeners);
        let began = Instant::now();
        let mut n = sh.active.lock().expect("active lock");
        loop {
            let now = Instant::now();
            let draining = *n > 0 && now < began + DRAIN_TIME;
            let writing = sh.writing.load(Ordering::SeqCst) > 0 && now < began + WRITE_END;
            if !(draining || writing) {
                break;
            }
            // Short waits: a finished write is not signalled under the lock.
            n = sh
                .idle
                .wait_timeout(n, Duration::from_millis(50))
                .expect("active lock")
                .0;
        }
        drop(n);
        if sh.signed_out.load(Ordering::SeqCst) {
            Ended::SignedOut
        } else {
            Ended::Stopped
        }
    }
}

/// Both loopback listeners on one port.
fn bind_both() -> Result<Vec<TcpListener>, String> {
    let mut last = String::new();
    for _ in 0..BIND_TRIES {
        let v4 = listen(IpAddr::V4(Ipv4Addr::LOCALHOST), 0).map_err(|e| e.to_string())?;
        let port = v4.local_addr().map_err(|e| e.to_string())?.port();
        match listen(IpAddr::V6(Ipv6Addr::LOCALHOST), port) {
            Ok(v6) => return Ok(vec![v4, v6]),
            Err(e) if no_ipv6(&e) => return Ok(vec![v4]),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                last = e.to_string();
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    Err(last)
}

/// A listening socket on `ip:port` with neither `SO_REUSEADDR` nor
/// `SO_REUSEPORT` (std's `bind` sets the first), so that from the bind on
/// no other socket can be bound to the same address and port. A port still
/// in use by an old connection is refused too; [`bind_both`] then takes
/// another.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn listen(ip: IpAddr, port: u16) -> std::io::Result<TcpListener> {
    use std::os::fd::FromRawFd;
    let fam = match ip {
        IpAddr::V4(_) => libc::AF_INET,
        IpAddr::V6(_) => libc::AF_INET6,
    };
    // Not passed on to the programs this one starts, as with std's `bind`.
    #[cfg(target_os = "linux")]
    let kind = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
    #[cfg(target_os = "macos")]
    let kind = libc::SOCK_STREAM;
    // SAFETY: socket(2) with constant arguments; the result is checked.
    #[allow(unsafe_code)]
    let fd = unsafe { libc::socket(fam, kind, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` is a socket just created and owned by nothing else; the
    // listener takes it over and closes it on drop (also on the errors
    // below).
    #[allow(unsafe_code)]
    let l = unsafe { TcpListener::from_raw_fd(fd) };
    let rc = match ip {
        IpAddr::V4(a) => {
            // SAFETY: sockaddr_in is plain data, valid when all zero.
            #[allow(unsafe_code)]
            let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
            #[cfg(target_os = "macos")]
            {
                sa.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
            }
            sa.sin_family = libc::AF_INET as libc::sa_family_t;
            sa.sin_port = port.to_be();
            sa.sin_addr.s_addr = u32::from_ne_bytes(a.octets());
            // SAFETY: `sa` is a valid sockaddr_in of the size passed.
            #[allow(unsafe_code)]
            unsafe {
                libc::bind(
                    fd,
                    (&sa as *const libc::sockaddr_in).cast(),
                    std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                )
            }
        }
        IpAddr::V6(a) => {
            // SAFETY: sockaddr_in6 is plain data, valid when all zero.
            #[allow(unsafe_code)]
            let mut sa: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
            #[cfg(target_os = "macos")]
            {
                sa.sin6_len = std::mem::size_of::<libc::sockaddr_in6>() as u8;
            }
            sa.sin6_family = libc::AF_INET6 as libc::sa_family_t;
            sa.sin6_port = port.to_be();
            sa.sin6_addr.s6_addr = a.octets();
            // SAFETY: `sa` is a valid sockaddr_in6 of the size passed.
            #[allow(unsafe_code)]
            unsafe {
                libc::bind(
                    fd,
                    (&sa as *const libc::sockaddr_in6).cast(),
                    std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
                )
            }
        }
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: listen(2) on our own bound socket.
    #[allow(unsafe_code)]
    let rc = unsafe { libc::listen(fd, 128) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(l)
}

/// Elsewhere `lfrg open` does not start; this keeps the crate building
/// (std's `bind` may set `SO_REUSEADDR`).
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn listen(ip: IpAddr, port: u16) -> std::io::Result<TcpListener> {
    TcpListener::bind(SocketAddr::new(ip, port))
}

// ------------------------------------------------------------- pages

/// One of `lfrg`'s own answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    /// No `lfrg_open` cookie of this run.
    NoCookie,
    /// The start link was used, expired or wrong.
    Link,
    /// Another `Host`.
    Host,
    /// A request refused by the fetch-metadata or `Origin` rules.
    Refused,
    /// A method or request shape not passed.
    Method,
    /// A path not passed.
    Path,
    /// A request too large.
    LargeRequest,
    /// The server could not be reached.
    Unreachable(&'static str),
    /// Another certificate.
    Pin,
    /// The token was refused.
    Token,
    /// `client.toml` changed.
    Config,
    /// The answer was too large.
    Large,
    /// No answer in time.
    Timeout,
    /// The answer could not be passed on.
    Upstream(&'static str),
    /// Signed out.
    SignedOut,
}

impl Page {
    fn of(f: &Fail) -> Page {
        match f {
            Fail::Unreachable(r) => Page::Unreachable(r),
            Fail::Pin => Page::Pin,
            Fail::Token => Page::Token,
            Fail::Config => Page::Config,
            Fail::Large => Page::Large,
            Fail::Timeout => Page::Timeout,
            Fail::Upstream(r) => Page::Upstream(r),
        }
    }

    /// Status, title and message (HTML, the server's name escaped).
    fn text(self, server: &str) -> (u16, &'static str, String) {
        let s = crate::open::html_escape(server);
        match self {
            Page::NoCookie => (
                403,
                "Not signed in here",
                "This address belongs to an lfrg open that did not open this browser. Run lfrg open in a terminal to open lanternfish here.".into(),
            ),
            Page::Link => (
                403,
                "Link already used",
                "This start link was already used or has expired. If this browser is not signed in, end that lfrg open (Ctrl-C in its terminal): another program may have used the link. Then run lfrg open again.".into(),
            ),
            Page::Host => (400, "Bad request", "This address is not served here.".into()),
            Page::Refused => (403, "Forbidden", "This request was refused.".into()),
            Page::Method => (405, "Not passed", "lfrg open does not pass this request.".into()),
            Page::Path => (
                404,
                "Not passed",
                "lfrg open does not pass this address. If a newer lanternfish server links here, update lfrg.".into(),
            ),
            Page::LargeRequest => (413, "Request too large", "This request is too large.".into()),
            Page::Unreachable(r) => (
                502,
                "Server not reachable",
                format!("lfrg open cannot reach the server at {s} ({r}). Nothing from the server is shown. If it is a lanternfish quick start, start it (lanternfish-quickstart start), then reload this page."),
            ),
            Page::Pin => (
                502,
                "Not the server lfrg was set up for",
                format!("The program at {s} presents another certificate than the pinned one, so nothing was sent to it. If it is a lanternfish quick start, start it; if another program holds its port, stop that program. If the certificate was renewed, end lfrg open (Ctrl-C) and run it again."),
            ),
            Page::Token => (
                502,
                "Token refused",
                "The server refused lfrg's token. Reload this page in a moment. If it stays: for a lanternfish quick start, lanternfish-quickstart start writes a new one that lfrg reads by itself; for a team server, ask your operator for a new lfrg setup line.".into(),
            ),
            Page::Config => (
                502,
                "Setup changed",
                "client.toml changed since lfrg open started (lfrg setup ran again, or the quick start renewed its certificate). End lfrg open (Ctrl-C) and run it again.".into(),
            ),
            Page::Large => (
                502,
                "Page too large",
                "The server's page is larger than lfrg open passes (32 MiB); nothing of it is shown.".into(),
            ),
            Page::Timeout => (
                504,
                "No answer in time",
                "The server did not answer within 150 seconds; nothing of the page is shown. Reload to try again.".into(),
            ),
            Page::Upstream(r) => (
                502,
                "Answer not passed",
                format!("The server's answer could not be passed on ({r}); nothing of it is shown."),
            ),
            Page::SignedOut => (
                200,
                "Signed out",
                "You are signed out, and lfrg open has ended. Run lfrg open again to sign in.".into(),
            ),
        }
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        406 => "Not Acceptable",
        409 => "Conflict",
        413 => "Content Too Large",
        422 => "Unprocessable Content",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Status",
    }
}

/// The fixed headers of `lfrg`'s own answers.
fn own_headers() -> Vec<(&'static str, String)> {
    vec![
        ("content-security-policy", CSP.into()),
        ("x-content-type-options", "nosniff".into()),
        ("x-frame-options", "DENY".into()),
        ("referrer-policy", "no-referrer".into()),
        ("cross-origin-resource-policy", "same-origin".into()),
        ("cache-control", "no-store".into()),
    ]
}

/// An answer: status, headers and body, written with an exact
/// `Content-Length` (except where HTTP has no body) and
/// `Connection: close`.
#[derive(Debug, Clone)]
struct Out {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
    /// The `Content-Length` written.
    length: Length,
}

/// Which `Content-Length` an answer carries.
#[derive(Debug, Clone)]
enum Length {
    /// The body's.
    Body,
    /// The server's own value, for a `HEAD`.
    Given(String),
    /// None (a `HEAD` the server gave none for).
    Absent,
}

impl Out {
    fn page(p: Page, server: &str) -> Out {
        let (status, title, msg) = p.text(server);
        let body = format!(
            "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>lfrg open: {title}</title></head><body><h1>{title}</h1><p>{msg}</p><p>This page is from lfrg open on this computer, not from the lanternfish server.</p></body></html>"
        );
        let mut headers = own_headers();
        headers.push(("content-type", "text/html; charset=utf-8".into()));
        Out {
            status,
            headers,
            body: body.into_bytes(),
            length: Length::Body,
        }
    }

    fn redirect(to: &str) -> Out {
        let mut headers = own_headers();
        headers.push(("location", to.into()));
        Out {
            status: 303,
            headers,
            body: Vec::new(),
            length: Length::Body,
        }
    }

    fn bytes(&self, head_only: bool) -> Vec<u8> {
        let mut h = format!("HTTP/1.1 {} {}\r\n", self.status, reason(self.status));
        for (n, v) in &self.headers {
            h.push_str(&format!("{n}: {v}\r\n"));
        }
        if self.status != 204 && self.status != 304 {
            match &self.length {
                Length::Given(l) => h.push_str(&format!("content-length: {l}\r\n")),
                Length::Body => h.push_str(&format!("content-length: {}\r\n", self.body.len())),
                Length::Absent => {}
            }
        }
        h.push_str("connection: close\r\n\r\n");
        let mut b = h.into_bytes();
        if !head_only {
            b.extend_from_slice(&self.body);
        }
        b
    }
}

// ------------------------------------------------------------- requests

/// A parsed request.
struct Req {
    method: String,
    target: String,
    headers: Vec<(String, Vec<u8>)>,
    /// Bytes read after the head.
    rest: Vec<u8>,
}

impl Req {
    fn all(&self, name: &str) -> impl Iterator<Item = &[u8]> {
        self.headers
            .iter()
            .filter(move |(n, _)| n == name)
            .map(|(_, v)| v.as_slice())
    }

    /// The value of a header given exactly once, as text.
    fn one(&self, name: &str) -> Option<&str> {
        let mut it = self.all(name);
        let v = it.next()?;
        if it.next().is_some() {
            return None;
        }
        std::str::from_utf8(v).ok()
    }

    fn has(&self, name: &str) -> bool {
        self.all(name).next().is_some()
    }

    fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or("")
    }

    fn query(&self) -> &str {
        self.target.split_once('?').map_or("", |(_, q)| q)
    }
}

/// What reading a request gave.
enum Got {
    /// A request.
    Req(Req),
    /// Close with nothing written.
    Close,
    /// Answer this page.
    Page(Page),
}

/// Read and parse one request head within [`READ_TIME`].
fn read_request(s: &mut TcpStream) -> Got {
    let until = Instant::now() + READ_TIME;
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 2048];
    let end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if buf.starts_with(b"PRI * HTTP/2.0") {
            return Got::Close;
        }
        if buf.len() > MAX_HEAD {
            return Got::Page(Page::LargeRequest);
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() || s.set_read_timeout(Some(left)).is_err() {
            return Got::Close;
        }
        match s.read(&mut chunk) {
            Ok(0) | Err(_) => return Got::Close,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    if end > MAX_HEAD {
        return Got::Page(Page::LargeRequest);
    }
    if buf.starts_with(b"PRI * HTTP/2.0") {
        return Got::Close;
    }
    let mut hs = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut r = httparse::Request::new(&mut hs);
    match r.parse(&buf[..end]) {
        Ok(httparse::Status::Complete(_)) => {}
        Err(httparse::Error::TooManyHeaders) => return Got::Page(Page::LargeRequest),
        _ => return Got::Page(Page::Host),
    }
    if !matches!(r.version, Some(0) | Some(1)) {
        return Got::Page(Page::Host);
    }
    let (Some(method), Some(target)) = (r.method, r.path) else {
        return Got::Page(Page::Host);
    };
    let req = Req {
        method: method.to_string(),
        target: target.to_string(),
        headers: r
            .headers
            .iter()
            .map(|h| (h.name.to_ascii_lowercase(), h.value.to_vec()))
            .collect(),
        rest: buf[end..].to_vec(),
    };
    Got::Req(req)
}

/// Is `p` an asset path: `/assets/<16 lowercase hex>/<app.css, app.js or
/// icon.svg>`?
fn is_asset(p: &str) -> bool {
    let Some(rest) = p.strip_prefix("/assets/") else {
        return false;
    };
    let Some((hash, name)) = rest.split_once('/') else {
        return false;
    };
    hash.len() == 16
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && matches!(name, "app.css" | "app.js" | "icon.svg")
}

/// The headers copied from the browser to the server: one line of
/// visible ASCII, at most 1 KiB, given once.
fn copied(req: &Req, post: bool) -> Vec<(&'static str, String)> {
    let mut names: Vec<&'static str> = vec![
        "accept",
        "accept-language",
        "if-none-match",
        "if-modified-since",
        "sec-fetch-site",
        "sec-fetch-mode",
        "sec-fetch-dest",
        "sec-fetch-user",
    ];
    if post {
        names.push("content-type");
    }
    names
        .into_iter()
        .filter_map(|n| {
            let v = req.one(n)?;
            (v.len() <= MAX_COPIED && v.bytes().all(|b| (0x20..0x7f).contains(&b)))
                .then(|| (n, v.to_string()))
        })
        .collect()
}

/// Does the request carry this run's cookie? Any one `lfrg_open` value
/// that matches is enough, so values set by a page elsewhere cannot lock
/// the user out.
fn has_cookie(req: &Req, want: &str) -> bool {
    let mut ok = false;
    for v in req.all("cookie") {
        for part in v.split(|b| *b == b';') {
            let part = part.trim_ascii();
            if let Some(val) = part.strip_prefix(format!("{COOKIE}=").as_bytes()) {
                ok |= ct_eq(val, want.as_bytes());
            }
        }
    }
    ok
}

/// The fetch-metadata rule for `GET` and `HEAD` (as the server's): from
/// another site, only a top-level navigation.
fn fetch_ok(req: &Req) -> bool {
    let sites: Vec<&[u8]> = req.all("sec-fetch-site").collect();
    match sites.as_slice() {
        [] => true,
        [s] if *s != b"cross-site" && *s != b"same-site" => true,
        [_] => {
            req.one("sec-fetch-mode") == Some("navigate")
                && req.one("sec-fetch-dest") == Some("document")
        }
        _ => false,
    }
}

/// The `Content-Length` of a request: `Ok(None)` without one.
fn content_length(req: &Req) -> Result<Option<usize>, ()> {
    let mut it = req.all("content-length");
    let Some(v) = it.next() else {
        return Ok(None);
    };
    if it.next().is_some() || v.is_empty() || v.len() > 9 || !v.iter().all(u8::is_ascii_digit) {
        return Err(());
    }
    std::str::from_utf8(v)
        .ok()
        .and_then(|s| s.parse().ok())
        .map(Some)
        .ok_or(())
}

/// A `Connection` header naming `upgrade`.
fn connection_upgrade(req: &Req) -> bool {
    req.all("connection").any(|v| {
        v.split(|b| *b == b',')
            .any(|t| t.trim_ascii().eq_ignore_ascii_case(b"upgrade"))
    })
}

impl Shared {
    fn page(&self, p: Page) -> Out {
        Out::page(p, &self.opts.server)
    }

    fn refused_notice(&self) {
        let now = self.opts.clock.mono();
        let mut last = self.last_refused.lock().expect("refused lock");
        if last.is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(60)) {
            *last = Some(now);
            (self.opts.notice)(Notice::Refused);
        }
    }

    /// `GET /.lfrg/start?code=…`.
    fn start(&self, req: &Req) -> Out {
        let site = req.one("sec-fetch-site");
        let direct = match site {
            None => !req.has("sec-fetch-site"),
            Some(s) => s == "none",
        };
        let given = req
            .query()
            .split('&')
            .find_map(|kv| kv.strip_prefix("code="))
            .unwrap_or("");
        if !direct || given.is_empty() {
            return self.page(Page::Link);
        }
        let mut code = self.code.lock().expect("code lock");
        let Some(c) = code.as_ref() else {
            drop(code);
            return self.spent_or_link(given);
        };
        if !ct_eq(c.value.as_bytes(), given.as_bytes()) {
            return self.page(Page::Link);
        }
        let mono_ok = self.opts.clock.mono().saturating_duration_since(c.mono) < CODE_LIFE;
        let wall_ok = self
            .opts
            .clock
            .wall()
            .duration_since(c.wall)
            .is_ok_and(|d| d < CODE_LIFE);
        let Some(c) = code.take() else {
            return self.page(Page::Link);
        };
        drop(code);
        *self.spent.lock().expect("spent lock") = Some(c.value);
        if !(mono_ok && wall_ok) {
            return self.page(Page::Link);
        }
        let mut out = Out::redirect("/");
        out.headers.push((
            "set-cookie",
            format!(
                "{COOKIE}={}; Path=/; HttpOnly; SameSite=Strict",
                self.cookie
            ),
        ));
        out
    }

    fn spent_or_link(&self, given: &str) -> Out {
        let spent = self.spent.lock().expect("spent lock");
        if spent
            .as_ref()
            .is_some_and(|s| ct_eq(s.as_bytes(), given.as_bytes()))
        {
            (self.opts.notice)(Notice::Reuse);
        }
        self.page(Page::Link)
    }

    /// The answer to one parsed request (`s` for reading a body).
    fn answer(&self, s: &mut TcpStream, req: &Req) -> Out {
        // Bounds.
        if req.has("transfer-encoding") || req.has("upgrade") || connection_upgrade(req) {
            return self.page(Page::Method);
        }
        if !req.target.starts_with('/') || req.target.starts_with("//") {
            return self.page(Page::Host);
        }
        // The exact Host.
        let host_ok = {
            let mut it = req.all("host");
            matches!((it.next(), it.next()), (Some(h), None) if h == self.host.as_bytes())
        };
        if !host_ok {
            return self.page(Page::Host);
        }
        let path = req.path();
        if req.method == "GET" && path == START_PATH {
            return self.start(req);
        }
        // The cookie, before anything about the path is said.
        if !has_cookie(req, &self.cookie) {
            return self.page(Page::NoCookie);
        }
        let Ok(length) = content_length(req) else {
            return self.page(Page::Method);
        };
        match req.method.as_str() {
            "GET" | "HEAD" => {
                if length.is_some_and(|n| n > 0) {
                    return self.page(Page::Method);
                }
                if path == "/login" {
                    return Out::redirect("/");
                }
                if !PAGES.contains(&path) && !is_asset(path) {
                    return self.page(Page::Path);
                }
                if !fetch_ok(req) {
                    return self.page(Page::Refused);
                }
                self.pass(req, None)
            }
            "POST" if path == "/logout" => {
                let origin_ok = req.one("origin") == Some(self.origin.as_str());
                let site_ok = match req.one("sec-fetch-site") {
                    None => !req.has("sec-fetch-site"),
                    Some(s) => s == "same-origin",
                };
                let ct_ok = req.one("content-type").is_some_and(|v| {
                    v.split(';')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .eq_ignore_ascii_case("application/x-www-form-urlencoded")
                });
                if !(origin_ok && site_ok && ct_ok) {
                    return self.page(Page::Refused);
                }
                let n = length.unwrap_or(0);
                if n > MAX_FORM {
                    return self.page(Page::LargeRequest);
                }
                let Some(body) = read_body(s, &req.rest, n) else {
                    return self.page(Page::Refused);
                };
                let out = self.pass(req, Some(body));
                if (300..400).contains(&out.status) {
                    self.signed_out.store(true, Ordering::SeqCst);
                    let mut o = self.page(Page::SignedOut);
                    o.headers
                        .push(("set-cookie", format!("{COOKIE}=; Path=/; Max-Age=0")));
                    o.headers.push(("clear-site-data", "\"cache\"".into()));
                    return o;
                }
                out
            }
            _ => self.page(Page::Method),
        }
    }

    /// Forward to the server and turn its answer into the browser's.
    fn pass(&self, req: &Req, body: Option<Vec<u8>>) -> Out {
        let post = body.is_some();
        let f = Forward {
            method: req.method.clone(),
            target: req.target.clone(),
            headers: copied(req, post),
            body,
        };
        match self.opts.upstream.forward(&f) {
            Ok(r) => self.passed(&req.method, r),
            Err(e) => self.page(Page::of(&e)),
        }
    }

    fn passed(&self, method: &str, r: Reply) -> Out {
        const PASSED: &[&str] = &[
            "content-type",
            "cache-control",
            "vary",
            "content-security-policy",
            "x-content-type-options",
            "x-frame-options",
            "referrer-policy",
            "cross-origin-opener-policy",
            "cross-origin-resource-policy",
            "clear-site-data",
            "etag",
            "last-modified",
            "server-timing",
        ];
        let mut headers: Vec<(&'static str, String)> = Vec::new();
        for (n, v) in &r.headers {
            if let Some(name) = PASSED.iter().find(|p| **p == n.as_str()) {
                headers.push((name, v.clone()));
            }
        }
        let mut locations = r.headers.iter().filter(|(n, _)| n == "location");
        if let Some((_, loc)) = locations.next() {
            if locations.next().is_some() || !on_this_page(loc) {
                return self.page(Page::Upstream("redirect outside this page"));
            }
            headers.push(("location", loc.to_string()));
        }
        if !headers.iter().any(|(n, _)| *n == "content-security-policy") {
            headers.retain(|(n, _)| {
                !matches!(
                    *n,
                    "x-content-type-options" | "x-frame-options" | "cache-control"
                )
            });
            headers.push(("content-security-policy", CSP.into()));
            headers.push(("x-content-type-options", "nosniff".into()));
            headers.push(("x-frame-options", "DENY".into()));
            headers.push(("cache-control", "no-store".into()));
        }
        let head = method == "HEAD";
        let length = if head {
            r.header("content-length")
                .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
                .map_or(Length::Absent, |v| Length::Given(v.to_string()))
        } else {
            Length::Body
        };
        Out {
            status: r.status,
            headers,
            body: if head { Vec::new() } else { r.body },
            length,
        }
    }
}

/// Is `loc` a path of this page? It must start with one `/` (a second `/`
/// or `\` would name another host) and hold visible ASCII only: browsers
/// drop tabs and line breaks from a URL, and trim spaces and control
/// bytes, so any of those could turn it into a link to another host.
fn on_this_page(loc: &str) -> bool {
    let b = loc.as_bytes();
    b.first() == Some(&b'/')
        && !matches!(b.get(1), Some(b'/') | Some(b'\\'))
        && b.iter().all(|c| c.is_ascii_graphic())
}

/// The body of `n` bytes: what was read with the head, then the rest.
fn read_body(s: &mut TcpStream, rest: &[u8], n: usize) -> Option<Vec<u8>> {
    if rest.len() > n {
        return None;
    }
    let mut body = rest.to_vec();
    let until = Instant::now() + READ_TIME;
    let mut chunk = [0u8; 2048];
    while body.len() < n {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() || s.set_read_timeout(Some(left)).is_err() {
            return None;
        }
        match s.read(&mut chunk[..(n - body.len()).min(2048)]) {
            Ok(0) | Err(_) => return None,
            Ok(k) => body.extend_from_slice(&chunk[..k]),
        }
    }
    Some(body)
}

/// Has the other end closed (or reset) the connection without sending a
/// byte? Asked without reading: the socket is readable and holds nothing.
#[cfg(unix)]
fn closed_unused(s: &TcpStream) -> bool {
    use std::os::fd::AsRawFd;
    let fd = s.as_raw_fd();
    let mut p = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd, count 1, no wait.
    #[allow(unsafe_code)]
    let ready = unsafe { libc::poll(&mut p, 1, 0) };
    if ready != 1 {
        return false;
    }
    let mut queued: libc::c_int = 0;
    // SAFETY: FIONREAD writes one c_int to the pointer given.
    #[allow(unsafe_code)]
    let r = unsafe { libc::ioctl(fd, libc::FIONREAD, &mut queued) };
    r == 0 && queued == 0
}

#[cfg(not(unix))]
fn closed_unused(_: &TcpStream) -> bool {
    false
}

/// Is `s` still connected to `theirs`, so that a lookup that has just
/// answered for that address answered for the other end of `s`?
///
/// A lookup goes by addresses. A client can connect, send and reset, and
/// another program can connect from the same port before the lookup runs:
/// its verdict is then about that program, while `s` still holds the first
/// one's bytes. But a connection's two addresses and ports belong to one
/// connection at a time: as long as `s` is connected, a new connection
/// from the same port cannot be established, since its packets reach `s`.
/// So a second program can be found only once `s` is disconnected, and a
/// disconnected socket never connects again. Connected after the lookup
/// therefore means connected during it, however the two are timed. What is
/// read afterwards comes from `s` alone, so a later change does no harm.
///
/// This holds on Linux and macOS alike. In both a reset takes the peer
/// address away (`getpeername` fails: `ENOTCONN`, on macOS also `EINVAL`),
/// and a client that only ended its sending side keeps it, so no live
/// connection is refused here.
fn still_connected(s: &TcpStream, theirs: SocketAddr) -> bool {
    s.peer_addr().is_ok_and(|a| a == theirs)
}

/// One connection, start to end.
fn connection(sh: &Shared, mut s: TcpStream) {
    let _ = s.set_nonblocking(false);
    let (Ok(ours), Ok(theirs)) = (s.local_addr(), s.peer_addr()) else {
        return;
    };
    // The peer check, before a byte is read.
    if !matches!(sh.opts.peer.lookup(ours, theirs), Verdict::One(_)) {
        // A connection its own program already closed unused (a browser
        // drops spare ones) is not worth a warning.
        if !closed_unused(&s) {
            sh.refused_notice();
        }
        let _ = s.shutdown(Shutdown::Both);
        return;
    }
    // The verdict must be about this connection. No warning: it is mostly
    // a browser that gave up, and whose program it was is not known.
    if !still_connected(&s, theirs) {
        return;
    }
    let _ = s.set_read_timeout(Some(READ_TIME));
    let _ = s.set_write_timeout(Some(READ_TIME));
    let mut first = [0u8; 1];
    match s.peek(&mut first) {
        Ok(1) if first[0] != 0x16 => {}
        _ => {
            let _ = s.shutdown(Shutdown::Both);
            return;
        }
    }
    let out = match read_request(&mut s) {
        Got::Close => {
            let _ = s.shutdown(Shutdown::Both);
            return;
        }
        Got::Page(p) => (sh.page(p), false),
        Got::Req(req) => {
            let out = sh.answer(&mut s, &req);
            (out, req.method == "HEAD")
        }
    };
    sh.writing.fetch_add(1, Ordering::SeqCst);
    let _ = s.write_all(&out.0.bytes(out.1)).and_then(|_| s.flush());
    let _ = s.shutdown(Shutdown::Write);
    sh.writing.fetch_sub(1, Ordering::SeqCst);
    sh.idle.notify_all();
    // Take what the browser still sends (an unread body) before closing,
    // so the close does not reset the connection under the answer: at
    // most 64 KiB, within LINGER in all.
    let until = Instant::now() + LINGER;
    let mut sink = [0u8; 4096];
    let mut drained = 0usize;
    while drained < (64 << 10) {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() || s.set_read_timeout(Some(left)).is_err() {
            break;
        }
        match s.read(&mut sink) {
            Ok(0) | Err(_) => break,
            Ok(n) => drained += n,
        }
    }
    if sh.signed_out.load(Ordering::SeqCst) {
        sh.stop.store(true, Ordering::SeqCst);
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    /// No other socket can be bound to the listener's port beside it.
    #[test]
    fn the_listeners_do_not_share_their_port() {
        for l in bind_both().unwrap() {
            for (name, opt) in [
                ("SO_REUSEADDR", libc::SO_REUSEADDR),
                ("SO_REUSEPORT", libc::SO_REUSEPORT),
            ] {
                let mut on: libc::c_int = -1;
                let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
                // SAFETY: `on` and `len` are valid for writes of the sizes
                // passed.
                #[allow(unsafe_code)]
                let rc = unsafe {
                    libc::getsockopt(
                        l.as_raw_fd(),
                        libc::SOL_SOCKET,
                        opt,
                        (&mut on as *mut libc::c_int).cast(),
                        &mut len,
                    )
                };
                assert_eq!((rc, on), (0, 0), "{name} on {l:?}");
            }
        }
    }

    /// Connected means to that very peer and not reset. A client that has
    /// only ended its sending side still waits for its answer.
    #[test]
    fn only_a_standing_connection_is_still_connected() {
        for l in bind_both().unwrap() {
            let mut a = TcpStream::connect(l.local_addr().unwrap()).unwrap();
            let (s, theirs) = l.accept().unwrap();
            assert!(still_connected(&s, theirs), "{l:?}");
            let mut other = theirs;
            other.set_port(theirs.port() ^ 1);
            assert!(!still_connected(&s, other), "{l:?}: another port");

            a.write_all(b"x").unwrap();
            a.shutdown(Shutdown::Write).unwrap();
            let mut got = Vec::new();
            (&s).read_to_end(&mut got).unwrap();
            assert_eq!(got, b"x");
            assert!(still_connected(&s, theirs), "{l:?}: half closed");

            let a = TcpStream::connect(l.local_addr().unwrap()).unwrap();
            let (s, theirs) = l.accept().unwrap();
            let now = libc::linger {
                l_onoff: 1,
                l_linger: 0,
            };
            // SAFETY: `now` is valid for reads of the size passed.
            #[allow(unsafe_code)]
            let rc = unsafe {
                libc::setsockopt(
                    a.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_LINGER,
                    (&now as *const libc::linger).cast(),
                    std::mem::size_of::<libc::linger>() as libc::socklen_t,
                )
            };
            assert_eq!(rc, 0);
            drop(a); // resets
            let until = Instant::now() + Duration::from_secs(5);
            while still_connected(&s, theirs) {
                assert!(Instant::now() < until, "{l:?}: reset, still connected");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}
