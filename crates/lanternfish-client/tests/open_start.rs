//! `lfrg open` from the command line: where it refuses to start (nothing
//! bound, no browser started), how it starts the browser (no link in any
//! argument), what it prints, and how it ends (signals, a sign-out in the
//! browser).

mod open_support;

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lanternfish_client::Sys;
use lanternfish_client::escape::Escaper;
use lanternfish_client::open::peer::{self, PeerLookup, Verdict};
use lanternfish_client::open::serve::SystemClock;
use lanternfish_client::open::{Hooks, Launch, OSASCRIPT, run_with};
use lanternfish_client::transport::{Tls, Transport, TransportError};
use open_support::*;

const TOK: &str = "tokAliceOne0123456789abcdef";

// ------------------------------------------------------------ a terminal

#[derive(Clone, Default)]
struct Buf(Arc<Mutex<Vec<u8>>>);

impl Write for Buf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Buf {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

struct Term {
    vars: Vec<(String, String)>,
    out: Buf,
    err: Buf,
    input: std::io::Cursor<Vec<u8>>,
}

impl Sys for Term {
    fn var(&self, k: &str) -> Option<String> {
        self.vars
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.clone())
    }
    fn out(&mut self) -> &mut dyn Write {
        &mut self.out
    }
    fn err(&mut self) -> &mut dyn Write {
        &mut self.err
    }
    fn out_is_tty(&self) -> bool {
        false
    }
    fn err_is_tty(&self) -> bool {
        false
    }
    fn transport(&self, _: &Tls) -> Result<Box<dyn Transport>, TransportError> {
        Err(TransportError::Refused("not in this test".into()))
    }
    fn input(&mut self) -> &mut dyn std::io::BufRead {
        &mut self.input
    }
    fn input_is_tty(&self) -> bool {
        false
    }
    fn sleep(&mut self, d: Duration) {
        std::thread::sleep(d);
    }
    fn open_browser(&mut self, _: &str) -> bool {
        panic!("lfrg open never uses the generic browser opener")
    }
}

fn term(h: &Home, extra: &[(&str, &str)]) -> Term {
    let mut vars: Vec<(String, String)> = h
        .vars()
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    for (k, v) in extra {
        vars.push((k.to_string(), v.to_string()));
    }
    Term {
        vars,
        out: Buf::default(),
        err: Buf::default(),
        input: std::io::Cursor::new(Vec::new()),
    }
}

// ------------------------------------------------------------ hooks

/// What a run did with its hooks.
#[derive(Default)]
struct Seen {
    launches: Mutex<Vec<Launch>>,
    bound: Mutex<Option<(String, u16)>>,
}

fn hooks(seen: &Arc<Seen>, launch_ok: bool) -> Hooks {
    let s = seen.clone();
    let r = seen.clone();
    Hooks {
        os: "macos",
        uids: (501, 501),
        peer: peer::system().map(Arc::from),
        launcher: Box::new(move |l: &Launch| {
            s.launches.lock().unwrap().push(l.clone());
            if launch_ok {
                Ok(())
            } else {
                Err("exit status: 1".into())
            }
        }),
        clock: Arc::new(SystemClock),
        timeout: Duration::from_secs(10),
        signals: false,
        stop: Arc::new(AtomicBool::new(false)),
        ready: Some(Box::new(move |host: &str, port: u16| {
            *r.bound.lock().unwrap() = Some((host.to_string(), port));
        })),
    }
}

fn argv(extra: &[&str]) -> Vec<String> {
    let mut v = vec!["lfrg".to_string(), "open".to_string()];
    v.extend(extra.iter().map(|s| s.to_string()));
    v
}

fn esc() -> Escaper {
    Escaper::for_stderr(false)
}

// ------------------------------------------------------------ a server

/// A scripted server that answers what `lfrg open` asks: who the token
/// is, the sign-in form, pages (`/search` after `delay`), and the sign-out.
struct Stub {
    s: Scripted,
    delay: Arc<Mutex<Duration>>,
}

fn ok(ctype: &str, body: &[u8], extra: &str) -> Vec<u8> {
    let mut b = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n{extra}\r\n",
        body.len()
    )
    .into_bytes();
    b.extend_from_slice(body);
    b
}

const FORM: &[u8] = br#"<form method="post" action="/logout"><input type="hidden" name="csrf" value="abc"><button>Sign out</button></form>"#;

fn stub(whoami: u16) -> Stub {
    stub_with(whoami, "")
}

/// As [`stub`], with `body` as the whoami answer's body when it is not 200.
fn stub_with(whoami: u16, body: &'static str) -> Stub {
    let delay = Arc::new(Mutex::new(Duration::ZERO));
    let d = delay.clone();
    let s = scripted(move |head| {
        let redirect = |to: &str, cookie: &str| {
            script(
                format!("HTTP/1.1 303 See Other\r\nlocation: {to}\r\n{cookie}content-length: 0\r\nconnection: close\r\n\r\n").into_bytes(),
                End::Notify,
            )
        };
        if head.starts_with("GET /v1/whoami ") {
            if whoami != 200 {
                return script(
                    format!(
                        "HTTP/1.1 {whoami} No\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .into_bytes(),
                    End::Notify,
                );
            }
            return script(
                ok("application/json", br#"{"principal":"alice"}"#, ""),
                End::Notify,
            );
        }
        if head.starts_with("GET /login ") {
            let form = br#"<form method="post" action="/login"><input type="hidden" name="csrf" value="abc"><input name="token"></form>"#;
            return script(ok("text/html", form, ""), End::Notify);
        }
        if head.starts_with("POST /login ") {
            return redirect("/", "set-cookie: __Host-lf_session=s; Path=/; Secure\r\n");
        }
        if head.starts_with("POST /logout ") {
            return redirect(
                "/login?signed_out=1",
                "set-cookie: __Host-lf_session=; Path=/; Max-Age=0\r\n",
            );
        }
        if head.starts_with("GET /search") {
            std::thread::sleep(*d.lock().unwrap());
            return script(ok("text/html", b"<p>SEARCHPAGE</p>", ""), End::Notify);
        }
        script(ok("text/html", FORM, ""), End::Notify)
    });
    Stub { s, delay }
}

impl Stub {
    fn count(&self, start: &str) -> usize {
        self.s
            .heads
            .lock()
            .unwrap()
            .iter()
            .filter(|h| h.starts_with(start))
            .count()
    }
}

/// A running `lfrg open` against `stub`.
struct Running {
    seen: Arc<Seen>,
    stop: Arc<AtomicBool>,
    err: Buf,
    out: Buf,
    done: std::sync::mpsc::Receiver<i32>,
}

fn start(stub: &Stub, extra: &[&str], launch_ok: bool, signals: bool) -> (Running, Home) {
    let h = home(&stub.s.url(), &stub.s.pin(), TOK);
    let mut t = term(&h, &[]);
    let (err, out) = (t.err.clone(), t.out.clone());
    let seen = Arc::new(Seen::default());
    let mut k = hooks(&seen, launch_ok);
    k.signals = signals;
    let stop = k.stop.clone();
    let a = argv(extra);
    let (tx, done) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let code = run_with(a, &mut t, &esc(), k);
        let _ = tx.send(code);
    });
    for _ in 0..200 {
        if seen.bound.lock().unwrap().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(seen.bound.lock().unwrap().is_some(), "{}", err.text());
    (
        Running {
            seen,
            stop,
            err,
            out,
            done,
        },
        h,
    )
}

impl Running {
    fn host(&self) -> (String, u16) {
        self.seen.bound.lock().unwrap().clone().unwrap()
    }
    fn addr(&self) -> String {
        format!("127.0.0.1:{}", self.host().1)
    }
    /// The start link the launcher was given on stdin.
    fn link(&self) -> String {
        let l = self.seen.launches.lock().unwrap();
        let text = String::from_utf8(l[0].stdin.clone()).unwrap();
        text.strip_prefix("open location \"")
            .and_then(|t| t.strip_suffix("\"\n"))
            .unwrap()
            .to_string()
    }
    /// Follow a start link like a browser typing it in: the cookie.
    fn browse(&self, link: &str) -> String {
        let (host, _) = self.host();
        let target = link.split_once(&host).unwrap().1;
        let raw = format!("GET {target} HTTP/1.1\r\nhost: {host}\r\n\r\n");
        let a = parse(send_to(&self.addr(), raw.as_bytes()));
        assert_eq!(a.status, 303, "{}", a.text());
        a.header("set-cookie")
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string()
    }
    fn get(&self, cookie: &str, target: &str) -> Resp {
        let (host, _) = self.host();
        let raw = format!("GET {target} HTTP/1.1\r\nhost: {host}\r\ncookie: {cookie}\r\n\r\n");
        parse(send_to(&self.addr(), raw.as_bytes()))
    }
    fn end(&self) -> i32 {
        self.stop.store(true, Ordering::SeqCst);
        self.wait()
    }
    fn wait(&self) -> i32 {
        self.done.recv_timeout(Duration::from_secs(20)).unwrap()
    }
}

/// A refused start: exit 2, the text, nothing bound, nothing launched.
fn refused(h: &Home, extra_vars: &[(&str, &str)], k: impl FnOnce(&mut Hooks)) -> String {
    let mut t = term(h, extra_vars);
    let (err, out) = (t.err.clone(), t.out.clone());
    let seen = Arc::new(Seen::default());
    let mut hk = hooks(&seen, true);
    k(&mut hk);
    let stop = hk.stop.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(run_with(argv(&[]), &mut t, &esc(), hk));
    });
    let code = rx.recv_timeout(Duration::from_secs(20));
    stop.store(true, Ordering::SeqCst);
    assert!(
        seen.bound.lock().unwrap().is_none(),
        "bound: {}",
        err.text()
    );
    assert!(seen.launches.lock().unwrap().is_empty(), "launched");
    assert_eq!(code, Ok(2), "{}", err.text());
    assert!(out.text().is_empty());
    err.text()
}

// ------------------------------------------------------------ tests

/// Linux, other systems, SSH sessions, root and setuid are refused.
#[test]
fn open_refuses_where_it_does_not_run() {
    let h = home("https://127.0.0.1:8765", &pin_of(&loopback_cert()), TOK);
    let e = refused(&h, &[], |k| k.os = "linux");
    assert_eq!(
        e,
        "lfrg open: not available on Linux yet; open https://127.0.0.1:8765/ in your browser instead.\n"
    );
    let e = refused(&h, &[], |k| k.os = "windows");
    assert_eq!(
        e,
        "lfrg open: not available on this system yet; open https://127.0.0.1:8765/ in your browser instead.\n"
    );
    for var in ["SSH_CONNECTION", "SSH_TTY"] {
        let e = refused(&h, &[(var, "10.0.0.1 22 10.0.0.2 51000")], |_| {});
        assert_eq!(
            e,
            "lfrg open: this is an SSH session, so the page would be served on this computer's loopback, which a browser on your own computer cannot reach. Run lfrg open on the computer you browse from, or open https://127.0.0.1:8765/ in your browser.\n"
        );
    }
    for uids in [(0, 0), (501, 0), (0, 501), (501, 502)] {
        let e = refused(&h, &[], |k| k.uids = uids);
        assert_eq!(
            e, "lfrg open: refusing to run as root or setuid; run it as yourself.\n",
            "{uids:?}"
        );
    }
}

/// A failing peer self-test refuses the start: nothing bound, no launch; the server session it made is ended.
#[test]
fn open_refuses_to_start_without_a_peer_check() {
    #[derive(Debug)]
    struct Blind;
    impl PeerLookup for Blind {
        fn lookup(&self, _: std::net::SocketAddr, _: std::net::SocketAddr) -> Verdict {
            Verdict::None
        }
    }
    let s = stub(200);
    let h = home(&s.s.url(), &s.s.pin(), TOK);
    let e = refused(&h, &[], |k| k.peer = Some(Arc::new(Blind)));
    assert!(e.ends_with(&format!(
        "lfrg open: cannot tell which user's program connects to a local port on this system, so it does not start; open {}/ in your browser instead.\n",
        s.s.url()
    )), "{e}");
    let e = refused(&h, &[], |k| k.peer = None);
    assert!(e.contains("cannot tell which user's program"), "{e}");
    assert_eq!(s.count("POST /logout "), 2);
}

/// At the start, `http://` sends no request and is refused; a server that
/// signs browsers in through an identity provider is refused; neither
/// binds or launches anything.
#[test]
fn open_refuses_unpinned_and_oidc() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let url = format!("http://127.0.0.1:{}", l.local_addr().unwrap().port());
    let h = home("https://unused.example", &pin_of(&loopback_cert()), TOK);
    write_private(
        &h.config().join("client.toml"),
        format!(
            "server = \"{url}\"\ntoken_file = \"{}\"\n",
            h.token_file().display()
        )
        .as_bytes(),
    );
    let e = refused(&h, &[], |_| {});
    assert_eq!(
        e,
        format!(
            "lfrg open: client.toml names {url} without a pinned certificate; lfrg open works only with a server set up by lfrg setup or by a lanternfish quick start that serves https (for an older quick start, run its up command once). Open {url}/ in your browser instead.\n"
        )
    );
    std::thread::sleep(Duration::from_millis(100));
    assert!(l.accept().is_err(), "a request was sent");

    let s = scripted(|head| {
        if head.starts_with("GET /v1/whoami ") {
            return script(
                ok("application/json", br#"{"principal":"alice"}"#, ""),
                End::Notify,
            );
        }
        script(
            b"HTTP/1.1 303 See Other\r\nlocation: https://idp.example/authorize?client_id=x\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_vec(),
            End::Notify,
        )
    });
    let h = home(&s.url(), &s.pin(), TOK);
    let e = refused(&h, &[], |_| {});
    let u = s.url();
    assert_eq!(
        e,
        format!(
            "lfrg open: {u} signs browsers in through your identity provider, which lfrg open does not do; open {u}/ in your browser and sign in there.\n"
        )
    );
    assert!(
        !s.heads
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.starts_with("POST "))
    );
}

/// The launcher runs exactly `/usr/bin/osascript` with no
/// arguments; the start link arrives only on its stdin and is not
/// printed. A failing launcher prints the start link and nothing else is run;
/// `--no-browser` runs nothing.
#[test]
fn open_launches_without_the_link_in_argv() {
    let s = stub(200);
    let (r, _h) = start(&s, &[], true, false);
    let link = r.link();
    {
        let l = r.seen.launches.lock().unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].program, OSASCRIPT);
        assert_eq!(l[0].program, "/usr/bin/osascript");
        assert!(l[0].args.is_empty());
    }
    let (host, port) = r.host();
    assert!(
        link.starts_with(&format!("http://{host}/.lfrg/start?code=")),
        "{link}"
    );
    assert!(!link.contains('"') && !link.contains('\\'));
    let cookie = r.browse(&link);
    assert_eq!(r.get(&cookie, "/search?q=x").status, 200);
    assert_eq!(r.end(), 0);
    let e = r.err.text();
    assert!(!e.contains("code="), "{e}");
    assert!(
        e.contains(&format!(
            "lfrg open: opening http://{host}/ in your browser\n           Keep this running while you use the page; Ctrl-C ends it.\n"
        )),
        "{e}"
    );
    assert!(host.ends_with(&format!(".localhost:{port}")));

    for (extra, ok, runs) in [(&[][..], false, 1), (&["--no-browser"][..], true, 0)] {
        let (r, _h) = start(&s, extra, ok, false);
        let e = r.err.text();
        assert_eq!(r.seen.launches.lock().unwrap().len(), runs, "{extra:?}");
        let (host, _) = r.host();
        let printed = e
            .lines()
            .find_map(|l| l.strip_prefix("  "))
            .filter(|l| l.starts_with("http://"))
            .unwrap_or_else(|| panic!("{e}"))
            .to_string();
        assert!(
            printed.starts_with(&format!("http://{host}/.lfrg/start?code=")),
            "{e}"
        );
        assert!(e.contains(
            "lfrg open: open this address in a browser on this computer within 2 minutes; it works once:\n"
        ));
        if !ok {
            assert!(
                e.contains("lfrg open: could not start the browser (osascript: exit status: 1).\n"),
                "{e}"
            );
        }
        assert!(!e.contains("opening http"), "{e}");
        assert!(!e.contains("use the address above"), "{e}");
        let cookie = r.browse(&printed);
        assert_eq!(r.get(&cookie, "/search?q=x").status, 200);
        assert_eq!(r.end(), 0);
    }
}

/// Each of SIGINT, SIGTERM and SIGHUP, with a response in
/// flight: it completes, the server session is ended, the port closes,
/// and the terminal says it ended. A sign-out in the browser gets the
/// signed-out page, then the end.
#[test]
fn open_ends_cleanly() {
    let s = stub(200);
    for (n, sig) in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP]
        .into_iter()
        .enumerate()
    {
        let (r, _h) = start(&s, &[], true, true);
        let cookie = r.browse(&r.link());
        *s.delay.lock().unwrap() = Duration::from_millis(1500);
        let addr = r.addr();
        let (host, _) = r.host();
        let c2 = cookie.clone();
        let inflight = std::thread::spawn(move || {
            let raw = format!("GET /search?q=x HTTP/1.1\r\nhost: {host}\r\ncookie: {c2}\r\n\r\n");
            parse(send_to(&addr, raw.as_bytes()))
        });
        std::thread::sleep(Duration::from_millis(400));
        // SAFETY: raise(3) with a signal whose handler `lfrg open` set.
        #[allow(unsafe_code)]
        unsafe {
            libc::raise(sig);
        }
        let a = inflight.join().unwrap();
        assert_eq!(a.status, 200, "signal {sig}");
        assert!(a.text().contains("SEARCHPAGE"));
        assert_eq!(r.wait(), 0);
        *s.delay.lock().unwrap() = Duration::ZERO;
        assert_eq!(s.count("POST /logout "), n + 1, "signal {sig}");
        assert!(
            std::net::TcpStream::connect(r.addr()).is_err(),
            "port still open"
        );
        let e = r.err.text();
        assert!(e.ends_with(
            "lfrg open: ended (signed out of the server). Close its browser tabs: the address no longer belongs to lanternfish, and another program could answer it.\n"
        ), "{e}");
    }

    let (r, _h) = start(&s, &[], true, false);
    let cookie = r.browse(&r.link());
    let (host, _) = r.host();
    let body = "csrf=abc";
    let raw = format!(
        "POST /logout HTTP/1.1\r\nhost: {host}\r\ncookie: {cookie}\r\norigin: http://{host}\r\nsec-fetch-site: same-origin\r\ncontent-type: application/x-www-form-urlencoded\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
    let a = parse(send_to(&r.addr(), raw.as_bytes()));
    assert_eq!(a.status, 200);
    assert!(a.titled("Signed out"));
    assert_eq!(
        a.header("set-cookie"),
        Some("lfrg_open=; Path=/; Max-Age=0")
    );
    assert_eq!(r.wait(), 0);
    let e = r.err.text();
    assert!(e.ends_with(
        "lfrg open: signed out in the browser; ended (signed out of the server). Close its browser tabs: the address no longer belongs to lanternfish, and another program could answer it.\n"
    ), "{e}");
    assert!(std::net::TcpStream::connect(r.addr()).is_err());
}

/// The token is on no line printed, on a normal run and on a refused
/// one, nor in anything the browser gets.
#[test]
fn open_never_shows_the_token() {
    let s = stub(200);
    let (r, _h) = start(&s, &["--no-browser"], true, false);
    let e = r.err.text();
    let link = e
        .lines()
        .find_map(|l| l.strip_prefix("  "))
        .unwrap()
        .to_string();
    let cookie = r.browse(&link);
    let mut seen = Vec::new();
    for t in ["/", "/search?q=x", "/repos", "/login"] {
        seen.extend(r.get(&cookie, t).raw);
    }
    assert_eq!(r.end(), 0);
    let all = format!(
        "{}{}{}",
        r.err.text(),
        r.out.text(),
        String::from_utf8_lossy(&seen)
    );
    assert!(!all.contains(TOK), "{all}");
    assert!(all.contains("signed in to"));
    assert!(all.contains("as alice (certificate sha256/"), "{all}");

    let bad = stub(401);
    let h = home(&bad.s.url(), &bad.s.pin(), TOK);
    let e = refused(&h, &[], |_| {});
    assert_eq!(
        e,
        "lfrg open: the server refused the token (401). For a lanternfish quick start: lanternfish-quickstart start rewrites lfrg's files. For a team server: ask your operator for a new lfrg setup line.\n"
    );
    assert!(!e.contains(TOK));
}

/// A server that does not serve its pages under client.toml's address
/// says so with a 403 that is not about the token: lfrg open names the
/// address, not the token. Any other 403 is the token's.
#[test]
fn open_names_the_address_when_the_server_refuses_it() {
    let s = stub_with(403, r#"{"error":{"code":"forbidden_host","message":"no"}}"#);
    let h = home(&s.s.url(), &s.s.pin(), TOK);
    let e = refused(&h, &[], |_| {});
    assert_eq!(
        e,
        format!(
            "lfrg open: {} does not serve its pages under this address (it answered 403); lfrg open needs client.toml's server to be the server's public address.\n",
            s.s.url()
        )
    );
    let s = stub_with(403, r#"{"error":{"code":"forbidden","message":"no"}}"#);
    let h = home(&s.s.url(), &s.s.pin(), TOK);
    let e = refused(&h, &[], |_| {});
    assert!(
        e.starts_with("lfrg open: the server refused the token (403)."),
        "{e}"
    );
}

/// The command is reserved: `lfrg open --help` is the command's help, not
/// a search for "open".
#[test]
fn open_is_a_command() {
    let h = home("https://127.0.0.1:8765", &pin_of(&loopback_cert()), TOK);
    let mut t = term(&h, &[]);
    let code = lanternfish_client::run(argv(&["--help"]), &mut t);
    assert_eq!(code, 0, "{}", t.err.text());
    assert!(t.out.text().contains("--no-browser"), "{}", t.out.text());
}
