//! `lfrg open`'s listener with a stand-in upstream: who may connect, the
//! exact `Host`, the one-time start link and its cookie, the routes it
//! passes, the fetch-metadata and `Origin` rules, the headers it copies
//! each way, and the bounds of a request. The browser is a raw TCP client.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use lanternfish_client::open::peer::{self, PeerLookup, Verdict};
use lanternfish_client::open::serve::{
    Clock, Ended, Fail, Forward, Notice, Options, Serve, Upstream,
};
use lanternfish_client::transport::Reply;

// ------------------------------------------------------------ harness

#[derive(Debug)]
struct TestClock {
    mono: Instant,
    wall: SystemTime,
    mono_ahead: Mutex<Duration>,
    /// Seconds the wall clock is moved (negative: back).
    wall_ahead: Mutex<i64>,
}

impl TestClock {
    fn new() -> Arc<TestClock> {
        Arc::new(TestClock {
            mono: Instant::now(),
            wall: SystemTime::now(),
            mono_ahead: Mutex::new(Duration::ZERO),
            wall_ahead: Mutex::new(0),
        })
    }
}

impl Clock for TestClock {
    fn mono(&self) -> Instant {
        self.mono + *self.mono_ahead.lock().unwrap()
    }
    fn wall(&self) -> SystemTime {
        let s = *self.wall_ahead.lock().unwrap();
        if s >= 0 {
            self.wall + Duration::from_secs(s as u64)
        } else {
            self.wall - Duration::from_secs((-s) as u64)
        }
    }
}

type Answer = dyn Fn(&Forward) -> Result<Reply, Fail> + Send + Sync;

struct Fake {
    seen: Mutex<Vec<Forward>>,
    answer: Box<Answer>,
}

impl std::fmt::Debug for Fake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Fake")
    }
}

impl Upstream for Fake {
    fn forward(&self, f: &Forward) -> Result<Reply, Fail> {
        self.seen.lock().unwrap().push(f.clone());
        (self.answer)(f)
    }
}

fn page(status: u16, body: &str) -> Reply {
    Reply {
        status,
        headers: vec![
            ("content-type".into(), "text/html; charset=utf-8".into()),
            (
                "content-security-policy".into(),
                "default-src 'none'; frame-ancestors 'none'".into(),
            ),
        ],
        body: body.as_bytes().to_vec(),
    }
}

#[derive(Debug)]
struct Fixed(Verdict);
impl PeerLookup for Fixed {
    fn lookup(&self, _: SocketAddr, _: SocketAddr) -> Verdict {
        self.0
    }
}

/// The system's lookup where there is one; the test client is this very
/// process, so it is found.
fn lookup() -> Arc<dyn PeerLookup> {
    match peer::system() {
        Some(l) => Arc::from(l),
        None => Arc::new(Fixed(Verdict::One(1))),
    }
}

struct Run {
    port: u16,
    name: String,
    start: String,
    addrs: Vec<SocketAddr>,
    fake: Arc<Fake>,
    clock: Arc<TestClock>,
    notices: Arc<Mutex<Vec<Notice>>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    done: Mutex<std::sync::mpsc::Receiver<Ended>>,
}

impl Run {
    fn host(&self) -> String {
        format!("{}:{}", self.name, self.port)
    }
    fn forwarded(&self) -> usize {
        self.fake.seen.lock().unwrap().len()
    }
    fn ended(&self) -> Option<Ended> {
        self.done
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(10))
            .ok()
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn run_with(
    peer: Arc<dyn PeerLookup>,
    answer: impl Fn(&Forward) -> Result<Reply, Fail> + Send + Sync + 'static,
) -> Run {
    let fake = Arc::new(Fake {
        seen: Mutex::new(Vec::new()),
        answer: Box::new(answer),
    });
    let clock = TestClock::new();
    let notices = Arc::new(Mutex::new(Vec::new()));
    let n2 = notices.clone();
    let s = Serve::bind(Options {
        server: "https://127.0.0.1:8765".into(),
        clock: clock.clone(),
        peer,
        upstream: fake.clone(),
        notice: Arc::new(move |n| n2.lock().unwrap().push(n)),
    })
    .unwrap();
    let (tx, done) = std::sync::mpsc::channel();
    let r = Run {
        port: s.port(),
        name: s.name().to_string(),
        start: s.start_url(),
        addrs: s.addrs(),
        fake,
        clock,
        notices,
        stop: s.stopper(),
        done: Mutex::new(done),
    };
    std::thread::spawn(move || {
        let _ = tx.send(s.run());
    });
    r
}

fn run() -> Run {
    run_with(lookup(), |_| Ok(page(200, "<p>page</p>")))
}

/// Send `raw` and read everything back.
fn send_to(addr: &str, raw: &[u8]) -> Vec<u8> {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let _ = s.write_all(raw);
    if raw.is_empty() {
        // Nothing to send: close our side (a half-closed client is no
        // longer established, so it is refused unread).
        let _ = s.shutdown(std::net::Shutdown::Write);
    }
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    out
}

fn send(r: &Run, raw: &[u8]) -> Vec<u8> {
    send_to(&format!("127.0.0.1:{}", r.port), raw)
}

/// A request with the run's `Host` and `extra` headers.
fn req(r: &Run, method: &str, target: &str, extra: &[(&str, &str)]) -> Vec<u8> {
    let mut s = format!("{method} {target} HTTP/1.1\r\nhost: {}\r\n", r.host());
    for (n, v) in extra {
        s.push_str(&format!("{n}: {v}\r\n"));
    }
    s.push_str("\r\n");
    send(r, s.as_bytes())
}

#[derive(Debug)]
struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    raw: Vec<u8>,
}

impl Resp {
    fn header(&self, n: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == n)
            .map(|(_, v)| v.as_str())
    }
    fn all(&self, n: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(k, _)| k == n)
            .map(|(_, v)| v.as_str())
            .collect()
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

fn parse(raw: Vec<u8>) -> Resp {
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or_else(|| panic!("no head in {:?}", String::from_utf8_lossy(&raw)))
        + 4;
    let head = String::from_utf8_lossy(&raw[..end - 4]).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    Resp {
        status,
        headers,
        body: raw[end..].to_vec(),
        raw: raw.clone(),
    }
}

/// Use the start link; returns the cookie value.
fn sign_in(r: &Run) -> String {
    let target = r.start.split_once(&r.host()).unwrap().1.to_string();
    let a = parse(req(r, "GET", &target, &[("sec-fetch-site", "none")]));
    assert_eq!(a.status, 303, "{}", a.text());
    let c = a.header("set-cookie").unwrap();
    c.strip_prefix("lfrg_open=")
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

fn start_target(r: &Run) -> String {
    r.start.split_once(&r.host()).unwrap().1.to_string()
}

fn has_title(a: &Resp, title: &str) -> bool {
    a.text()
        .contains(&format!("<title>lfrg open: {title}</title>"))
}

// ------------------------------------------------------------ tests

/// A connection whose other end is not found among the user's
/// programs is closed with nothing written, and nothing is forwarded.
#[test]
fn open_refuses_a_peer_of_another_user() {
    let r = run_with(Arc::new(Fixed(Verdict::None)), |_| Ok(page(200, "x")));
    for _ in 0..2 {
        let out = req(&r, "GET", &start_target(&r), &[]);
        assert!(out.is_empty(), "{}", String::from_utf8_lossy(&out));
    }
    let r2 = run_with(Arc::new(Fixed(Verdict::Many)), |_| Ok(page(200, "x")));
    assert!(req(&r2, "GET", "/search", &[]).is_empty());
    assert_eq!(r.forwarded() + r2.forwarded(), 0);
    // The terminal says so once a minute, not per connection.
    assert_eq!(*r.notices.lock().unwrap(), vec![Notice::Refused]);
    // The start link still works for the user's own browser: nothing was
    // read from the refused connections.
    assert!(r.fake.seen.lock().unwrap().is_empty());
}

/// Only the exact per-run name and port is served.
#[test]
fn open_refuses_another_host() {
    let r = run();
    let cookie = sign_in(&r);
    let c = format!("lfrg_open={cookie}");
    for host in [
        format!("other.example:{}", r.port),
        format!("127.0.0.1:{}", r.port),
        format!("localhost:{}", r.port),
        format!("[::1]:{}", r.port),
        format!("{}:{}", r.name, r.port + 1),
        r.name.clone(),
        r.name.to_ascii_uppercase() + &format!(":{}", r.port),
    ] {
        let raw = format!("GET /search?q=x HTTP/1.1\r\nhost: {host}\r\ncookie: {c}\r\n\r\n");
        let a = parse(send(&r, raw.as_bytes()));
        assert_eq!(a.status, 400, "{host}");
        assert!(has_title(&a, "Bad request"), "{host}");
    }
    let none = format!("GET /search HTTP/1.1\r\ncookie: {c}\r\n\r\n");
    assert_eq!(parse(send(&r, none.as_bytes())).status, 400);
    let two = format!(
        "GET /search HTTP/1.1\r\nhost: {h}\r\nhost: {h}\r\ncookie: {c}\r\n\r\n",
        h = r.host()
    );
    assert_eq!(parse(send(&r, two.as_bytes())).status, 400);
    assert_eq!(r.forwarded(), 0);
    let a = parse(req(&r, "GET", "/search?q=x", &[("cookie", &c)]));
    assert_eq!(a.status, 200);
    assert_eq!(r.forwarded(), 1);
}

/// Without this run's cookie every path gets the same page, and
/// nothing is forwarded; one right value among several is enough.
#[test]
fn open_requires_the_cookie_on_every_path() {
    let r = run();
    let other = run();
    let cookie = sign_in(&r);
    let other_cookie = sign_in(&other);
    let mut seen: Option<Vec<u8>> = None;
    for cookie_line in [
        None,
        Some("lfrg_open=wrong".to_string()),
        Some(format!("lfrg_open={other_cookie}")),
        Some(format!("lfrg_open={}", &cookie[..cookie.len() - 1])),
        Some(format!("x_lfrg_open={cookie}")),
    ] {
        for target in [
            "/search?q=x",
            "/file?repo=h/hidden/secret&path=a.go",
            "/v1/whoami",
            "/no/such/path",
            "/",
        ] {
            let mut extra = vec![];
            if let Some(c) = &cookie_line {
                extra.push(("cookie", c.as_str()));
            }
            let a = parse(req(&r, "GET", target, &extra));
            assert_eq!(a.status, 403, "{target} {cookie_line:?}");
            assert!(has_title(&a, "Not signed in here"));
            assert!(a.header("set-cookie").is_none());
            match &seen {
                None => seen = Some(a.raw.clone()),
                Some(s) => assert_eq!(s, &a.raw, "{target} {cookie_line:?}"),
            }
        }
    }
    // A POST without the cookie too.
    let a = parse(req(&r, "POST", "/logout", &[]));
    assert_eq!(Some(&a.raw), seen.as_ref());
    assert_eq!(r.forwarded(), 0);

    let several = format!("lfrg_open=junk; lfrg_open={cookie}; lfrg_open=more");
    let a = parse(req(&r, "GET", "/search?q=x", &[("cookie", &several)]));
    assert_eq!(a.status, 200);
    let a = parse(req(
        &r,
        "GET",
        "/search?q=y",
        &[
            ("cookie", "lfrg_open=junk"),
            ("cookie", &format!("lfrg_open={cookie}")),
        ],
    ));
    assert_eq!(a.status, 200);
    assert_eq!(r.forwarded(), 2);
}

/// Safari sends no `SameSite=Strict` cookie on a same-site navigation from
/// another port of the same name: such a page load gets the clear
/// not-signed-in page, the same bytes as any request without the cookie.
#[test]
fn open_same_site_navigation_without_the_cookie_gets_the_clear_page() {
    let r = run();
    let _ = sign_in(&r);
    let plain = parse(req(&r, "GET", "/search?q=x", &[]));
    let nav = parse(req(
        &r,
        "GET",
        "/search?q=x",
        &[
            ("sec-fetch-site", "same-site"),
            ("sec-fetch-mode", "navigate"),
            ("sec-fetch-dest", "document"),
            ("sec-fetch-user", "?1"),
        ],
    ));
    assert_eq!(nav.status, 403);
    assert!(has_title(&nav, "Not signed in here"));
    assert_eq!(nav.raw, plain.raw);
    assert_eq!(r.forwarded(), 0);
}

/// The start link works once.
#[test]
fn open_start_code_works_once() {
    let r = run();
    let target = start_target(&r);
    let a = parse(req(&r, "GET", &target, &[]));
    assert_eq!(a.status, 303);
    assert_eq!(a.header("location"), Some("/"));
    assert_eq!(a.header("referrer-policy"), Some("no-referrer"));
    let b = parse(req(&r, "GET", &target, &[]));
    assert_eq!(b.status, 403);
    assert!(has_title(&b, "Link already used"));
    assert!(b.header("set-cookie").is_none());
    assert_eq!(*r.notices.lock().unwrap(), vec![Notice::Reuse]);
    // A wrong code is refused, and is not a reuse.
    let c = parse(req(&r, "GET", "/.lfrg/start?code=AAAA", &[]));
    assert_eq!(c.status, 403);
    assert!(c.header("set-cookie").is_none());
    assert_eq!(r.notices.lock().unwrap().len(), 1);
    assert_eq!(r.forwarded(), 0);
}

/// A start link older than two minutes by either clock is
/// refused, as is one whose wall-clock issue time lies in the future.
#[test]
fn open_start_code_expires() {
    let cases: [(&str, u64, i64); 3] = [
        ("monotonic clock only", 121, 0),
        ("wall clock only", 0, 121),
        ("wall clock set back", 0, -1),
    ];
    for (why, mono, wall) in cases {
        let r = run();
        *r.clock.mono_ahead.lock().unwrap() = Duration::from_secs(mono);
        *r.clock.wall_ahead.lock().unwrap() = wall;
        let a = parse(req(&r, "GET", &start_target(&r), &[]));
        assert_eq!(a.status, 403, "{why}");
        assert!(has_title(&a, "Link already used"), "{why}");
        assert!(a.header("set-cookie").is_none(), "{why}");
    }
    let r = run();
    *r.clock.mono_ahead.lock().unwrap() = Duration::from_secs(119);
    *r.clock.wall_ahead.lock().unwrap() = 119;
    let a = parse(req(&r, "GET", &start_target(&r), &[]));
    assert_eq!(a.status, 303);
}

/// Only a direct navigation (`Sec-Fetch-Site` absent or `none`)
/// uses the start link; a refused try does not spend it.
#[test]
fn open_start_code_needs_a_direct_navigation() {
    let r = run();
    let target = start_target(&r);
    for site in ["same-origin", "same-site", "cross-site", "nonsense"] {
        let a = parse(req(
            &r,
            "GET",
            &target,
            &[
                ("sec-fetch-site", site),
                ("sec-fetch-mode", "navigate"),
                ("sec-fetch-dest", "document"),
            ],
        ));
        assert_eq!(a.status, 403, "{site}");
        assert!(a.header("set-cookie").is_none(), "{site}");
    }
    let a = parse(req(&r, "GET", &target, &[]));
    assert_eq!(a.status, 303, "absent");
    let r = run();
    let a = parse(req(
        &r,
        "GET",
        &start_target(&r),
        &[("sec-fetch-site", "none")],
    ));
    assert_eq!(a.status, 303, "none");
}

/// Of sixteen parallel uses of the start link exactly one gets a
/// cookie.
#[test]
fn open_start_code_is_taken_once_in_parallel() {
    let r = Arc::new(run());
    let target = start_target(&r);
    let gate = Arc::new(std::sync::Barrier::new(16));
    let handles: Vec<_> = (0..16)
        .map(|_| {
            let (r, target, gate) = (r.clone(), target.clone(), gate.clone());
            std::thread::spawn(move || {
                gate.wait();
                parse(req(&r, "GET", &target, &[]))
            })
        })
        .collect();
    let answers: Vec<Resp> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let cookies = answers
        .iter()
        .filter(|a| a.header("set-cookie").is_some())
        .count();
    assert_eq!(cookies, 1);
    assert_eq!(answers.iter().filter(|a| a.status == 303).count(), 1);
}

/// From another site only a top-level document navigation is
/// passed.
#[test]
fn open_applies_fetch_metadata() {
    let r = run();
    let c = format!("lfrg_open={}", sign_in(&r));
    for site in ["same-site", "cross-site"] {
        for (mode, dest) in [
            ("no-cors", "image"),
            ("navigate", "iframe"),
            ("no-cors", "script"),
            ("cors", "empty"),
            ("navigate", "empty"),
        ] {
            let a = parse(req(
                &r,
                "GET",
                "/search?q=x",
                &[
                    ("cookie", &c),
                    ("sec-fetch-site", site),
                    ("sec-fetch-mode", mode),
                    ("sec-fetch-dest", dest),
                ],
            ));
            assert_eq!(a.status, 403, "{site} {mode} {dest}");
            assert!(has_title(&a, "Forbidden"));
        }
    }
    let a = parse(req(
        &r,
        "GET",
        "/assets/0123456789abcdef/app.js",
        &[
            ("cookie", &c),
            ("sec-fetch-site", "cross-site"),
            ("sec-fetch-mode", "no-cors"),
            ("sec-fetch-dest", "script"),
        ],
    ));
    assert_eq!(a.status, 403);
    assert_eq!(r.forwarded(), 0);
    for site in ["same-site", "cross-site"] {
        let a = parse(req(
            &r,
            "GET",
            "/search?q=x",
            &[
                ("cookie", &c),
                ("sec-fetch-site", site),
                ("sec-fetch-mode", "navigate"),
                ("sec-fetch-dest", "document"),
            ],
        ));
        assert_eq!(a.status, 200, "{site}");
    }
    let a = parse(req(
        &r,
        "GET",
        "/assets/0123456789abcdef/icon.svg",
        &[
            ("cookie", &c),
            ("sec-fetch-site", "same-origin"),
            ("sec-fetch-mode", "no-cors"),
            ("sec-fetch-dest", "image"),
        ],
    ));
    assert_eq!(a.status, 200);
    assert_eq!(r.forwarded(), 3);
    // The headers go on to the server, which checks them again.
    let seen = r.fake.seen.lock().unwrap();
    assert!(
        seen[0]
            .headers
            .contains(&("sec-fetch-site", "same-site".to_string()))
    );
}

fn logout(r: &Run, extra: &[(&str, &str)]) -> Resp {
    let body = "csrf=abc";
    let mut s = format!(
        "POST /logout HTTP/1.1\r\nhost: {}\r\ncontent-length: {}\r\n",
        r.host(),
        body.len()
    );
    for (n, v) in extra {
        s.push_str(&format!("{n}: {v}\r\n"));
    }
    s.push_str("\r\n");
    s.push_str(body);
    parse(send(r, s.as_bytes()))
}

/// A sign-out is passed only from this run's own page.
#[test]
fn open_refuses_a_foreign_origin_post() {
    let r = run_with(lookup(), |f| {
        if f.method == "POST" {
            let mut p = page(303, "");
            p.headers
                .push(("location".into(), "/login?signed_out=1".into()));
            p.headers.push((
                "set-cookie".into(),
                "__Host-lf_session=; Path=/; Max-Age=0".into(),
            ));
            Ok(p)
        } else {
            Ok(page(200, "x"))
        }
    });
    let c = format!("lfrg_open={}", sign_in(&r));
    let own = format!("http://{}", r.host());
    let other = format!("http://127.0.0.1:{}", r.port + 1);
    let form = "application/x-www-form-urlencoded";
    let refused: Vec<Vec<(&str, &str)>> = vec![
        vec![("cookie", &c), ("origin", &other), ("content-type", form)],
        vec![("cookie", &c), ("content-type", form)],
        vec![("cookie", &c), ("origin", "null"), ("content-type", form)],
        vec![
            ("cookie", &c),
            ("origin", &own),
            ("content-type", form),
            ("sec-fetch-site", "same-site"),
        ],
        vec![
            ("cookie", &c),
            ("origin", &own),
            ("content-type", form),
            ("sec-fetch-site", "cross-site"),
        ],
        vec![
            ("cookie", &c),
            ("origin", &own),
            ("content-type", "text/plain"),
        ],
        vec![("cookie", &c), ("origin", &own)],
    ];
    for h in refused {
        let a = logout(&r, &h);
        assert_eq!(a.status, 403, "{h:?}");
        assert!(has_title(&a, "Forbidden"), "{h:?}");
    }
    assert_eq!(r.forwarded(), 0);
    assert!(r.done.lock().unwrap().try_recv().is_err(), "still serving");
    let a = parse(req(&r, "GET", "/search", &[("cookie", &c)]));
    assert_eq!(a.status, 200);

    let a = logout(
        &r,
        &[
            ("cookie", &c),
            ("origin", &own),
            (
                "content-type",
                "application/x-www-form-urlencoded; charset=utf-8",
            ),
            ("sec-fetch-site", "same-origin"),
        ],
    );
    assert_eq!(a.status, 200);
    assert!(has_title(&a, "Signed out"));
    assert_eq!(a.all("set-cookie"), vec!["lfrg_open=; Path=/; Max-Age=0"]);
    assert_eq!(a.header("clear-site-data"), Some("\"cache\""));
    let seen = r.fake.seen.lock().unwrap().clone();
    let post = seen.last().unwrap();
    assert_eq!(post.method, "POST");
    assert_eq!(post.body.as_deref(), Some(&b"csrf=abc"[..]));
    assert_eq!(r.ended(), Some(Ended::SignedOut));
}

/// Only the UI's routes are passed.
#[test]
fn open_passes_only_ui_routes() {
    let r = run();
    let c = format!("lfrg_open={}", sign_in(&r));
    for (method, target, status) in [
        ("GET", "/v1/whoami", 404),
        ("GET", "/v1/tools/search_code", 404),
        ("POST", "/v1/tools/search_code", 405),
        ("POST", "/mcp", 405),
        ("GET", "/mcp", 404),
        ("GET", "/auth/callback?code=x&state=y", 404),
        ("GET", "/assets/../v1/whoami", 404),
        ("GET", "/assets/0123456789ABCDEF/app.css", 404),
        ("GET", "/assets/0123456789abcde/app.css", 404),
        ("GET", "/assets/0123456789abcdef/other.css", 404),
        ("GET", "/assets/0123456789abcdef/app.css/x", 404),
        ("GET", "/se%61rch", 404),
        ("GET", "/search/", 404),
        ("GET", "/logout", 404),
        ("GET", "/healthz", 404),
        ("POST", "/login", 405),
        ("POST", "/search", 405),
        ("PUT", "/search", 405),
        ("DELETE", "/search", 405),
        ("OPTIONS", "/search", 405),
        ("PATCH", "/logout", 405),
    ] {
        let a = parse(req(&r, method, target, &[("cookie", &c)]));
        assert_eq!(a.status, status, "{method} {target}");
    }
    assert_eq!(r.forwarded(), 0);
    let a = parse(req(&r, "GET", "/login?return_to=%2F", &[("cookie", &c)]));
    assert_eq!(a.status, 303);
    assert_eq!(a.header("location"), Some("/"));
    assert_eq!(r.forwarded(), 0);
    for p in [
        "/",
        "/search?q=x",
        "/file",
        "/repos",
        "/tree",
        "/compare",
        "/symbol",
        "/find",
        "/explain",
        "/commits",
        "/commit",
        "/history",
        "/blame",
        "/assets/0123456789abcdef/app.css",
        "/assets/0123456789abcdef/app.js",
        "/assets/0123456789abcdef/icon.svg",
    ] {
        let a = parse(req(&r, "GET", p, &[("cookie", &c)]));
        assert_eq!(a.status, 200, "{p}");
    }
    let a = parse(req(&r, "HEAD", "/search?q=x", &[("cookie", &c)]));
    assert_eq!(a.status, 200);
    assert_eq!(r.forwarded(), 17);
}

/// The server's cookies and HSTS never reach the browser; only
/// listed answer headers do.
#[test]
fn open_never_passes_a_server_cookie() {
    let r = run_with(lookup(), |_| {
        let mut p = page(200, "x");
        for (n, v) in [
            (
                "set-cookie",
                "__Host-lf_session=live; Path=/; Secure; HttpOnly",
            ),
            ("set-cookie", "__Host-lf_login=x; Path=/; Secure"),
            ("strict-transport-security", "max-age=31536000"),
            ("access-control-allow-origin", "*"),
            ("x-other", "y"),
            ("etag", "\"e\""),
            ("vary", "Cookie"),
        ] {
            p.headers.push((n.into(), v.into()));
        }
        Ok(p)
    });
    let c = format!("lfrg_open={}", sign_in(&r));
    for p in ["/", "/search?q=x", "/assets/0123456789abcdef/app.css"] {
        for m in ["GET", "HEAD"] {
            let a = parse(req(&r, m, p, &[("cookie", &c)]));
            assert_eq!(a.status, 200);
            assert!(a.all("set-cookie").is_empty(), "{m} {p}");
            for n in [
                "strict-transport-security",
                "access-control-allow-origin",
                "x-other",
            ] {
                assert!(a.header(n).is_none(), "{m} {p} {n}");
            }
            assert_eq!(a.header("etag"), Some("\"e\""));
            assert_eq!(a.header("vary"), Some("Cookie"));
            let raw = String::from_utf8_lossy(&a.raw).into_owned();
            assert!(!raw.contains("__Host-lf_"), "{m} {p}");
        }
    }
}

/// The browser's credentials and other headers never reach the
/// server; only listed ones are copied.
#[test]
fn open_drops_browser_credentials() {
    let r = run();
    let c = format!("lfrg_open={}; __Host-lf_session=live-id", sign_in(&r));
    let a = parse(req(
        &r,
        "GET",
        "/search?q=x",
        &[
            ("cookie", &c),
            ("cookie", "__Host-lf_session=other"),
            ("authorization", "Bearer browser-token"),
            ("referer", "http://other.example/"),
            ("forwarded", "for=1.2.3.4"),
            ("x-forwarded-for", "1.2.3.4"),
            ("x-forwarded-host", "other.example"),
            ("proxy-authorization", "Basic eA=="),
            ("te", "trailers"),
            ("range", "bytes=0-10"),
            ("accept-encoding", "gzip"),
            ("origin", "http://other.example"),
            ("accept", "text/html"),
            ("accept-language", "en"),
            ("if-none-match", "\"e\""),
            ("if-modified-since", "Wed, 21 Oct 2015 07:28:00 GMT"),
            ("sec-fetch-site", "same-origin"),
            ("sec-fetch-mode", "navigate"),
            ("sec-fetch-dest", "document"),
            ("sec-fetch-user", "?1"),
            ("content-type", "text/plain"),
            ("user-agent", "Browser/1"),
        ],
    ));
    assert_eq!(a.status, 200);
    let seen = r.fake.seen.lock().unwrap();
    let names: Vec<&str> = seen[0].headers.iter().map(|(n, _)| *n).collect();
    assert_eq!(
        names,
        vec![
            "accept",
            "accept-language",
            "if-none-match",
            "if-modified-since",
            "sec-fetch-site",
            "sec-fetch-mode",
            "sec-fetch-dest",
            "sec-fetch-user"
        ]
    );
    let all = format!("{:?}", seen[0]);
    for gone in [
        "browser-token",
        "live-id",
        "lfrg_open",
        "1.2.3.4",
        "other.example",
        "Browser/1",
    ] {
        assert!(!all.contains(gone), "{gone} reached the server");
    }
    // A header that is not one line of visible ASCII is not copied.
    drop(seen);
    let _ = req(
        &r,
        "GET",
        "/search",
        &[("cookie", &c), ("accept", "text/h\u{e9}ml")],
    );
    let seen = r.fake.seen.lock().unwrap();
    assert!(seen[1].headers.iter().all(|(n, _)| *n != "accept"));
}

/// A redirect is passed only to a path of this page.
#[test]
fn open_refuses_unsafe_redirects() {
    let loc = Arc::new(Mutex::new(Vec::<String>::new()));
    let l2 = loc.clone();
    let r = run_with(lookup(), move |_| {
        let mut p = page(303, "");
        for l in l2.lock().unwrap().iter() {
            p.headers.push(("location".into(), l.clone()));
        }
        Ok(p)
    });
    let c = format!("lfrg_open={}", sign_in(&r));
    for bad in [
        &["https://elsewhere.example/"][..],
        &["//other.example/x"],
        &["/\\other.example"],
        &[""],
        &["search"],
        &["http://127.0.0.1/"],
        // Browsers drop tabs and line breaks inside a URL and trim spaces
        // and control bytes around it.
        &["/\t/other.example/"],
        &["/\n/other.example/"],
        &["/\r/other.example/"],
        &["/ /other.example/"],
        &["/\x0b/other.example/"],
        &["/\x7f"],
        &["/search?q=a b"],
        // Two answers to "where": a browser may take either.
        &["/search", "//other.example/"],
    ] {
        *loc.lock().unwrap() = bad.iter().map(|s| s.to_string()).collect();
        let a = parse(req(&r, "GET", "/search", &[("cookie", &c)]));
        assert_eq!(a.status, 502, "{bad:?}");
        assert!(has_title(&a, "Answer not passed"), "{bad:?}");
        assert!(a.text().contains("(redirect outside this page)"));
        assert!(a.header("location").is_none());
    }
    *loc.lock().unwrap() = vec!["/search?q=1".into()];
    let a = parse(req(&r, "GET", "/", &[("cookie", &c)]));
    assert_eq!(a.status, 303);
    assert_eq!(a.header("location"), Some("/search?q=1"));
}

/// Each out-of-bounds request gets its fixed refusal, with
/// nothing forwarded; a TLS ClientHello or an HTTP/2 preface gets nothing
/// at all.
#[test]
fn open_bounds_requests() {
    let r = run();
    let c = format!("lfrg_open={}", sign_in(&r));
    let h = r.host();
    let big = "a".repeat(17 << 10);
    let many: String = (0..65).map(|i| format!("x-h{i}: v\r\n")).collect();
    let form = "application/x-www-form-urlencoded";
    let own = format!("http://{h}");
    let nine = "a".repeat(9 << 10);
    let cases: Vec<(&str, String, u16)> = vec![
        (
            "head over 16 KiB",
            format!("GET /search HTTP/1.1\r\nhost: {h}\r\ncookie: {c}\r\nx-big: {big}\r\n\r\n"),
            413,
        ),
        (
            "65 headers",
            format!("GET /search HTTP/1.1\r\nhost: {h}\r\ncookie: {c}\r\n{many}\r\n"),
            413,
        ),
        (
            "chunked",
            format!(
                "POST /logout HTTP/1.1\r\nhost: {h}\r\ncookie: {c}\r\norigin: {own}\r\ncontent-type: {form}\r\ntransfer-encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n"
            ),
            405,
        ),
        (
            "a 9 KiB body",
            format!(
                "POST /logout HTTP/1.1\r\nhost: {h}\r\ncookie: {c}\r\norigin: {own}\r\ncontent-type: {form}\r\ncontent-length: {}\r\n\r\n{nine}",
                nine.len()
            ),
            413,
        ),
        (
            "a body on a GET",
            format!(
                "GET /search HTTP/1.1\r\nhost: {h}\r\ncookie: {c}\r\ncontent-length: 3\r\n\r\nabc"
            ),
            405,
        ),
        (
            "two lengths",
            format!(
                "POST /logout HTTP/1.1\r\nhost: {h}\r\ncookie: {c}\r\norigin: {own}\r\ncontent-type: {form}\r\ncontent-length: 3\r\ncontent-length: 3\r\n\r\nabc"
            ),
            405,
        ),
        (
            "absolute-form target",
            format!("GET http://{h}/search HTTP/1.1\r\nhost: {h}\r\ncookie: {c}\r\n\r\n"),
            400,
        ),
        (
            "//x",
            format!("GET //x HTTP/1.1\r\nhost: {h}\r\ncookie: {c}\r\n\r\n"),
            400,
        ),
        (
            "asterisk",
            format!("OPTIONS * HTTP/1.1\r\nhost: {h}\r\ncookie: {c}\r\n\r\n"),
            400,
        ),
        (
            "upgrade",
            format!(
                "GET /search HTTP/1.1\r\nhost: {h}\r\ncookie: {c}\r\nupgrade: websocket\r\nconnection: Upgrade\r\n\r\n"
            ),
            405,
        ),
        (
            "connection: upgrade",
            format!(
                "GET /search HTTP/1.1\r\nhost: {h}\r\ncookie: {c}\r\nconnection: keep-alive, upgrade\r\n\r\n"
            ),
            405,
        ),
        (
            "HTTP/0.9-like",
            format!("GET /search\r\nhost: {h}\r\n\r\n"),
            400,
        ),
        ("garbage", "\x01\x02\x03 nonsense\r\n\r\n".to_string(), 400),
    ];
    for (why, raw, status) in cases {
        let a = parse(send(&r, raw.as_bytes()));
        assert_eq!(a.status, status, "{why}");
    }
    for (why, raw) in [
        (
            "TLS ClientHello",
            b"\x16\x03\x01\x02\x00\x01\x00\x01\xfc\x03\x03".to_vec(),
        ),
        (
            "HTTP/2 preface",
            b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec(),
        ),
        ("nothing", Vec::new()),
    ] {
        assert!(send(&r, &raw).is_empty(), "{why}");
    }
    assert_eq!(r.forwarded(), 0);
}

/// The cookie is host-only, with no lifetime, on a name of the
/// specified form, and both loopback addresses hold the port.
#[test]
fn open_cookie_is_host_only_on_the_name() {
    let r = run();
    let target = start_target(&r);
    let a = parse(req(&r, "GET", &target, &[]));
    let sc = a.header("set-cookie").unwrap().to_string();
    let parts: Vec<&str> = sc.split("; ").collect();
    assert_eq!(&parts[1..], &["Path=/", "HttpOnly", "SameSite=Strict"]);
    let value = parts[0].strip_prefix("lfrg_open=").unwrap();
    assert_eq!(value.len(), 43);
    assert!(
        value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    );
    let label = r
        .name
        .strip_prefix("lf-")
        .and_then(|n| n.strip_suffix(".localhost"))
        .unwrap();
    assert_eq!(label.len(), 16);
    assert!(
        label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b))
    );
    let code = target.strip_prefix("/.lfrg/start?code=").unwrap();
    assert_eq!(code.len(), 43);
    // Own pages carry the fixed headers.
    for (n, v) in [
        (
            "content-security-policy",
            "default-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        ),
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "DENY"),
        ("cache-control", "no-store"),
        ("connection", "close"),
    ] {
        assert_eq!(a.header(n), Some(v), "{n}");
    }
    let v4 = format!("127.0.0.1:{}", r.port);
    assert!(r.addrs.contains(&v4.parse().unwrap()));
    let c = format!("lfrg_open={value}");
    for addr in [v4, format!("[::1]:{}", r.port)] {
        if addr.starts_with('[') && !r.addrs.contains(&addr.parse().unwrap()) {
            continue;
        }
        let raw = format!(
            "GET /search HTTP/1.1\r\nhost: {}\r\ncookie: {c}\r\n\r\n",
            r.host()
        );
        let a = parse(send_to(&addr, raw.as_bytes()));
        assert_eq!(a.status, 200, "{addr}");
    }
    assert!(
        r.addrs.iter().any(|a| a.is_ipv6()) || std::net::TcpListener::bind("[::1]:0").is_err(),
        "[::1] not held"
    );
}

/// Answers that need no body keep the server's framing: a HEAD keeps the
/// server's length, a 304 carries none; an answer without a policy gets
/// lfrg's.
#[test]
fn open_frames_passed_answers() {
    let r = run_with(lookup(), |f| {
        if f.target == "/repos" {
            return Ok(Reply {
                status: 304,
                headers: vec![("etag".into(), "\"e\"".into())],
                body: vec![],
            });
        }
        if f.target == "/tree" {
            return Ok(Reply {
                status: 404,
                headers: vec![
                    ("content-type".into(), "application/json".into()),
                    ("cache-control".into(), "public".into()),
                ],
                body: b"{}".to_vec(),
            });
        }
        let mut p = page(200, "");
        if f.method == "HEAD" {
            p.headers.push(("content-length".into(), "1234".into()));
        } else {
            p.body = b"hello".to_vec();
        }
        Ok(p)
    });
    let c = format!("lfrg_open={}", sign_in(&r));
    let a = parse(req(&r, "HEAD", "/search", &[("cookie", &c)]));
    assert_eq!(a.header("content-length"), Some("1234"));
    assert!(a.body.is_empty());
    let a = parse(req(&r, "GET", "/search", &[("cookie", &c)]));
    assert_eq!(a.header("content-length"), Some("5"));
    assert_eq!(a.body, b"hello");
    let a = parse(req(&r, "GET", "/repos", &[("cookie", &c)]));
    assert_eq!(a.status, 304);
    assert!(a.header("content-length").is_none());
    let a = parse(req(&r, "GET", "/tree", &[("cookie", &c)]));
    assert_eq!(a.status, 404);
    assert_eq!(a.body, b"{}");
    assert_eq!(
        a.header("content-security-policy"),
        Some("default-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'")
    );
    assert_eq!(a.header("cache-control"), Some("no-store"));
    assert_eq!(a.header("x-frame-options"), Some("DENY"));
}

/// The upstream's failures are lfrg's own pages, never a 200.
#[test]
fn open_shows_upstream_failures_as_its_own_pages() {
    let which = Arc::new(Mutex::new(Fail::Pin));
    let w2 = which.clone();
    let r = run_with(lookup(), move |_| Err(w2.lock().unwrap().clone()));
    let c = format!("lfrg_open={}", sign_in(&r));
    for (f, status, title) in [
        (
            Fail::Unreachable("connection refused"),
            502,
            "Server not reachable",
        ),
        (Fail::Pin, 502, "Not the server lfrg was set up for"),
        (Fail::Token, 502, "Token refused"),
        (Fail::Config, 502, "Setup changed"),
        (Fail::Large, 502, "Page too large"),
        (Fail::Timeout, 504, "No answer in time"),
        (Fail::Upstream("malformed"), 502, "Answer not passed"),
    ] {
        *which.lock().unwrap() = f.clone();
        let a = parse(req(&r, "GET", "/search", &[("cookie", &c)]));
        assert_eq!(a.status, status, "{f:?}");
        assert!(has_title(&a, title), "{f:?}");
    }
}

/// A wrong code does not use up the start link: the right one still works
/// afterwards.
#[test]
fn open_wrong_start_code_leaves_the_link_usable() {
    let r = run();
    for wrong in ["AAAA", "x", &format!("{}x", &start_target(&r)[18..])] {
        let a = parse(req(&r, "GET", &format!("/.lfrg/start?code={wrong}"), &[]));
        assert_eq!(a.status, 403, "{wrong}");
        assert!(a.header("set-cookie").is_none());
    }
    let a = parse(req(&r, "GET", &start_target(&r), &[]));
    assert_eq!(a.status, 303, "{}", a.text());
    assert!(a.header("set-cookie").is_some());
    assert!(r.notices.lock().unwrap().is_empty());
}

/// A lookup that reports each call, then answers what `then` finds.
#[derive(Debug)]
struct Reported {
    then: Arc<dyn PeerLookup>,
    called: Mutex<std::sync::mpsc::Sender<()>>,
    /// Held until the test lets the lookup answer.
    gate: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

impl PeerLookup for Reported {
    fn lookup(&self, ours: SocketAddr, theirs: SocketAddr) -> Verdict {
        let _ = self.called.lock().unwrap().send(());
        if let Some(g) = self.gate.lock().unwrap().as_ref() {
            let _ = g.recv_timeout(Duration::from_secs(10));
        }
        self.then.lookup(ours, theirs)
    }
}

/// The peer check comes first: it runs while the client has sent nothing,
/// so nothing of a refused program's request is ever read.
#[test]
fn open_checks_the_peer_before_reading() {
    let (tx, called) = std::sync::mpsc::channel();
    let look = Arc::new(Reported {
        then: Arc::new(Fixed(Verdict::One(1))),
        called: Mutex::new(tx),
        gate: Mutex::new(None),
    });
    let r = run_with(look, |_| Ok(page(200, "x")));
    let mut s = TcpStream::connect(format!("127.0.0.1:{}", r.port)).unwrap();
    assert!(
        called.recv_timeout(Duration::from_secs(3)).is_ok(),
        "no peer check before the first byte"
    );
    // The connection then goes on as usual.
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let target = start_target(&r);
    write!(s, "GET {target} HTTP/1.1\r\nhost: {}\r\n\r\n", r.host()).unwrap();
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    assert_eq!(parse(out).status, 303);
}

/// A connection its own program closed before the peer check is not
/// reported as refused (a browser drops spare connections); one still
/// open is, once.
#[test]
fn open_reports_only_refusals_of_open_connections() {
    let (tx, called) = std::sync::mpsc::channel();
    let (open_gate, gate) = std::sync::mpsc::channel();
    let look = Arc::new(Reported {
        then: Arc::new(Fixed(Verdict::None)),
        called: Mutex::new(tx),
        gate: Mutex::new(Some(gate)),
    });
    let r = run_with(look, |_| Ok(page(200, "x")));
    let addr = format!("127.0.0.1:{}", r.port);
    let s = TcpStream::connect(&addr).unwrap();
    called.recv_timeout(Duration::from_secs(5)).unwrap();
    drop(s);
    std::thread::sleep(Duration::from_millis(200));
    open_gate.send(()).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    assert!(r.notices.lock().unwrap().is_empty());
    // A program that keeps its connection open is refused and reported.
    let mut s = TcpStream::connect(&addr).unwrap();
    called.recv_timeout(Duration::from_secs(5)).unwrap();
    open_gate.send(()).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    assert!(out.is_empty());
    assert_eq!(*r.notices.lock().unwrap(), vec![Notice::Refused]);
}

/// A refused program that has sent bytes is reported, also when it has
/// closed its connection since.
#[test]
fn open_reports_a_refused_connection_that_sent_bytes() {
    let (tx, called) = std::sync::mpsc::channel();
    let (open_gate, gate) = std::sync::mpsc::channel();
    let look = Arc::new(Reported {
        then: Arc::new(Fixed(Verdict::None)),
        called: Mutex::new(tx),
        gate: Mutex::new(Some(gate)),
    });
    let r = run_with(look, |_| Ok(page(200, "x")));
    let mut s = TcpStream::connect(format!("127.0.0.1:{}", r.port)).unwrap();
    called.recv_timeout(Duration::from_secs(5)).unwrap();
    write!(s, "GET / HTTP/1.1\r\nhost: {}\r\n\r\n", r.host()).unwrap();
    drop(s);
    std::thread::sleep(Duration::from_millis(200));
    open_gate.send(()).unwrap();
    let t0 = Instant::now();
    while r.notices.lock().unwrap().is_empty() && t0.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(*r.notices.lock().unwrap(), vec![Notice::Refused]);
}

/// A client on 127.0.0.1 whose own port is `from` (0: any). Dropped, it
/// resets the connection, so its port is free at once.
fn resetting_client(from: u16, to: u16) -> std::io::Result<TcpStream> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let s = tokio::net::TcpSocket::new_v4()?;
        s.bind(SocketAddr::from(([127, 0, 0, 1], from)))?;
        let s = s.connect(SocketAddr::from(([127, 0, 0, 1], to))).await?;
        s.set_zero_linger()?;
        s.into_std()
    })
}

/// `first` connects and sends the start link, and resets; this process
/// then connects from the same port, and only then does the first
/// connection's lookup run. It finds the second client, which is the
/// user's: what the first one sent must not be read for it.
///
/// macOS also refuses to set a timeout on a connection that was reset, and
/// the request is then not read either, so there this passes without the
/// check after the lookup; a unit test in `serve.rs` covers that check.
fn a_replaced_client_is_refused(first: impl FnOnce(u16) -> TcpStream) {
    let (tx, called) = std::sync::mpsc::channel();
    let (open_gate, gate) = std::sync::mpsc::channel();
    let look = Arc::new(Reported {
        then: lookup(),
        called: Mutex::new(tx),
        gate: Mutex::new(Some(gate)),
    });
    let r = run_with(look, |_| Ok(page(200, "x")));
    let mut a = first(r.port);
    let from = a.local_addr().unwrap();
    called.recv_timeout(Duration::from_secs(5)).unwrap();
    let target = start_target(&r);
    write!(a, "GET {target} HTTP/1.1\r\nhost: {}\r\n\r\n", r.host()).unwrap();
    drop(a);
    std::thread::sleep(Duration::from_millis(200));
    let b = resetting_client(from.port(), r.port).unwrap();
    // The lookup that now runs answers for `b`.
    let ours = SocketAddr::from(([127, 0, 0, 1], r.port));
    assert!(matches!(lookup().lookup(ours, from), Verdict::One(_)));
    drop(open_gate);
    std::thread::sleep(Duration::from_millis(500));
    // The start link was not used: it still works.
    let a = parse(send(
        &r,
        format!("GET {target} HTTP/1.1\r\nhost: {}\r\n\r\n", r.host()).as_bytes(),
    ));
    assert_eq!(a.status, 303, "the first client's request was served");
    drop(b);
}

#[test]
fn open_refuses_a_client_replaced_before_the_lookup() {
    a_replaced_client_is_refused(|to| resetting_client(0, to).unwrap());
}

/// The same with a first client of another account.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs root, to connect as another user; run with --ignored"]
fn open_refuses_another_users_client_replaced_by_the_users() {
    const OTHER: libc::uid_t = 54321;
    a_replaced_client_is_refused(|to| {
        // The system call, unlike the libc function, changes this one
        // thread only; it ends with the closure.
        let a = std::thread::spawn(move || {
            // SAFETY: setresuid(2) takes three integers; -1 keeps an id.
            #[allow(unsafe_code)]
            let rc = unsafe { libc::syscall(libc::SYS_setresuid, -1, OTHER, -1) };
            assert_eq!(rc, 0, "only root can connect as another user");
            resetting_client(0, to).unwrap()
        })
        .join()
        .unwrap();
        // It is the other account's: the lookup refuses it.
        let (ours, theirs) = (a.peer_addr().unwrap(), a.local_addr().unwrap());
        assert_eq!(lookup().lookup(ours, theirs), Verdict::None);
        a
    });
}

/// After its answer a connection keeps reading what the client still
/// sends for two seconds in all, not two seconds per byte.
#[test]
fn open_closes_a_trickling_connection() {
    let r = run();
    let mut s = TcpStream::connect(format!("127.0.0.1:{}", r.port)).unwrap();
    // A body the GET may not have: the answer is written before it is read.
    write!(
        s,
        "GET /search HTTP/1.1\r\nhost: {}\r\ncontent-length: 1000000\r\n\r\n",
        r.host()
    )
    .unwrap();
    let t0 = Instant::now();
    let mut closed = None;
    while t0.elapsed() < Duration::from_secs(8) {
        if s.write_all(b"x").is_err() {
            closed = Some(t0.elapsed());
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    let closed = closed.expect("still open after 8 s");
    assert!(closed < Duration::from_secs(5), "{closed:?}");
}

/// At the end, an answer already being written is finished before
/// serving returns, though it takes longer than requests in flight may.
#[test]
fn open_end_finishes_an_answer_being_written() {
    let big = vec![b'a'; 8 << 20];
    let r = run_with(lookup(), move |_| {
        let mut p = page(200, "");
        p.body = big.clone();
        Ok(p)
    });
    let c = format!("lfrg_open={}", sign_in(&r));
    let mut s = TcpStream::connect(format!("127.0.0.1:{}", r.port)).unwrap();
    write!(
        s,
        "GET /search HTTP/1.1\r\nhost: {}\r\ncookie: {c}\r\n\r\n",
        r.host()
    )
    .unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let mut first = [0u8; 1024];
    s.read_exact(&mut first).unwrap();
    // The answer is being written; the end begins; the reader is slow.
    r.stop.store(true, Ordering::SeqCst);
    std::thread::sleep(Duration::from_secs(7));
    let early = r.done.lock().unwrap().try_recv().ok();
    let mut rest = Vec::new();
    let _ = s.read_to_end(&mut rest);
    let mut all = first.to_vec();
    all.extend(rest);
    let a = parse(all);
    assert_eq!(a.body.len(), 8 << 20);
    assert_eq!(early, None, "serving ended while the answer was written");
    assert_eq!(r.ended(), Some(Ended::Stopped));
}
