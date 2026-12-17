//! `lfrg open` end to end: its own session with the real server (the UI
//! router behind a TLS terminator, pinned), the listener, and a raw
//! browser. Pages pass whole and byte for byte; the session signs in again
//! after a restart or a new token; a changed setup or another certificate
//! stops it; answers whose end is not proven never reach the browser.

mod open_support;
mod support;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lanternfish_client::open::peer::{self, PeerLookup, Verdict};
use lanternfish_client::open::serve::{
    Ended, Forward, Notice, Options, Serve, SystemClock, Upstream,
};
use lanternfish_client::open::session::{Session, StartError};
use lanternfish_server::http::{HttpConfig, router};
use lanternfish_server::principal::{Authenticator, StaticTokens, token_hash_hex};
use lanternfish_server::snapshot::IndexSnapshot;
use lanternfish_server::web::UiConfig;
use open_support::*;
use serde_json::json;
use support::{RepoSpec, build_index, core, make_corpus, tmp, visibility};

const TOK: &str = "tokAliceOne0123456789abcdef";
const TOK2: &str = "tokAliceTwo0123456789abcdef";
const TOK3: &str = "tokAliceThree0123456789abcd";

// ------------------------------------------------------------ the server

struct World {
    term: Term,
    snap: Arc<dyn IndexSnapshot>,
    home: Home,
    _dir: tempfile::TempDir,
}

fn big_text() -> Vec<u8> {
    let line: String = "<a href=\"x\">&amp;'q'</a> ".repeat(18);
    let mut s = String::new();
    for i in 0..2000 {
        s.push_str(&format!("{i} Needle {line}\n"));
    }
    s.into_bytes()
}

fn auth(token: &str) -> Arc<dyn Authenticator> {
    let t = json!({"tokens": [
        {"blake3": token_hash_hex(token), "principal": {"id": "alice", "display": "alice@example.test"}},
    ]});
    Arc::new(StaticTokens::from_json_str(&t.to_string()).unwrap())
}

/// A fresh server (a new session store) accepting `token`, for the public
/// URL `public`; returns its plain address.
fn backend(snap: &Arc<dyn IndexSnapshot>, token: &str, public: &str) -> String {
    let vis = visibility(json!({"principals": {"alice": ["h/acme/alpha"], "bob": ["h/acme/*"]}}));
    let cfg = HttpConfig {
        ui: Some(UiConfig::new(public).unwrap()),
        ..Default::default()
    };
    let app = router(Arc::new(core(snap, vis)), auth(token), &cfg);
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let addr = l.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let l = tokio::net::TcpListener::from_std(l).unwrap();
            axum::serve(l, app).await.unwrap();
        });
    });
    addr
}

fn world() -> World {
    let dir = tmp();
    let files = |extra: bool| {
        let mut f: Vec<(&'static str, Vec<u8>)> =
            vec![("src/a.go", b"package a\n\nfunc Needle() {}\n".to_vec())];
        if extra {
            f.push(("big.txt", big_text()));
        }
        f
    };
    let spec: Vec<RepoSpec> = vec![
        ("h/acme/alpha", "main", vec![("main", files(true))]),
        ("h/acme/hidden", "main", vec![("main", files(false))]),
    ];
    let m = make_corpus(&dir.path().join("a"), &spec);
    let snap = build_index(&m, &dir.path().join("idx"));
    let cert = loopback_cert();
    let term = terminator(&cert);
    term.swap_backend(&backend(&snap, TOK, &term.url()));
    let home = home(&term.url(), &pin_of(&cert), TOK);
    World {
        term,
        snap,
        home,
        _dir: dir,
    }
}

impl World {
    /// Replace the server behind the terminator (a restart): `token` is
    /// the one it accepts.
    fn restart(&self, token: &str) {
        self.term
            .swap_backend(&backend(&self.snap, token, &self.term.url()));
        std::thread::sleep(Duration::from_millis(100));
    }
}

// ------------------------------------------------------------ lfrg open

fn lookup() -> Arc<dyn PeerLookup> {
    #[derive(Debug)]
    struct Any;
    impl PeerLookup for Any {
        fn lookup(&self, _: std::net::SocketAddr, _: std::net::SocketAddr) -> Verdict {
            Verdict::One(1)
        }
    }
    match peer::system() {
        Some(l) => Arc::from(l),
        None => Arc::new(Any),
    }
}

struct Open {
    port: u16,
    host: String,
    cookie: String,
    _session: Arc<Session>,
    stop: Arc<AtomicBool>,
    done: Mutex<std::sync::mpsc::Receiver<Ended>>,
    /// Every byte the browser received.
    seen: Mutex<Vec<u8>>,
}

impl Drop for Open {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn open_with(session: Session) -> Open {
    session.sign_in().expect("signed in");
    let session = Arc::new(session);
    let notice: Arc<dyn Fn(Notice) + Send + Sync> = Arc::new(|_| {});
    let s = Serve::bind(Options {
        server: session.server().to_string(),
        clock: Arc::new(SystemClock),
        peer: lookup(),
        upstream: session.clone(),
        notice,
    })
    .unwrap();
    let (port, host) = (s.port(), format!("{}:{}", s.name(), s.port()));
    let start = s.start_url();
    let stop = s.stopper();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(s.run());
    });
    let target = start.split_once(&host).unwrap().1.to_string();
    let raw = format!("GET {target} HTTP/1.1\r\nhost: {host}\r\n\r\n");
    let a = parse(send_to(&format!("127.0.0.1:{port}"), raw.as_bytes()));
    assert_eq!(a.status, 303);
    let cookie = a
        .header("set-cookie")
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    Open {
        port,
        host,
        cookie,
        _session: session,
        stop,
        done: Mutex::new(rx),
        seen: Mutex::new(a.raw),
    }
}

fn open(w: &World) -> Open {
    open_with(Session::new(w.home.env(), Duration::from_secs(20)).unwrap())
}

impl Open {
    fn send(&self, method: &str, target: &str, extra: &[(&str, &str)], body: &str) -> Resp {
        let mut s = format!(
            "{method} {target} HTTP/1.1\r\nhost: {}\r\ncookie: {}\r\n",
            self.host, self.cookie
        );
        for (n, v) in extra {
            s.push_str(&format!("{n}: {v}\r\n"));
        }
        if !body.is_empty() {
            s.push_str(&format!("content-length: {}\r\n", body.len()));
        }
        s.push_str("\r\n");
        s.push_str(body);
        let raw = send_to(&format!("127.0.0.1:{}", self.port), s.as_bytes());
        self.seen.lock().unwrap().extend_from_slice(&raw);
        parse(raw)
    }
    fn get(&self, target: &str) -> Resp {
        self.send("GET", target, &[], "")
    }
    fn logout(&self, csrf: &str) -> Resp {
        let origin = format!("http://{}", self.host);
        self.send(
            "POST",
            "/logout",
            &[
                ("origin", &origin),
                ("content-type", "application/x-www-form-urlencoded"),
                ("sec-fetch-site", "same-origin"),
            ],
            &format!("csrf={csrf}"),
        )
    }
    fn ended(&self) -> Option<Ended> {
        self.done
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(10))
            .ok()
    }
}

/// A second, direct client of the same principal.
fn direct(w: &World) -> Session {
    let s = Session::new(w.home.env(), Duration::from_secs(20)).unwrap();
    s.sign_in().unwrap();
    s
}

fn fetch(s: &Session, method: &str, target: &str) -> lanternfish_client::transport::Reply {
    s.forward(&Forward {
        method: method.into(),
        target: target.into(),
        headers: vec![],
        body: None,
    })
    .unwrap()
}

// ------------------------------------------------------------ tests

const ALLOWED: &[&str] = &[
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
    "location",
    "content-length",
    "connection",
];

/// Test 15: status and body equal a direct client's, as the same
/// principal; headers follow the allowlist; a `HEAD` keeps the server's
/// length.
#[test]
fn open_passes_pages_byte_for_byte() {
    let w = world();
    let o = open(&w);
    let d = direct(&w);
    let assets = lanternfish_server::web::asset_paths();
    for target in [
        "/",
        "/search?q=Needle",
        "/search?q=Needle&repo=h%2Facme%2Falpha&files=src%2F*",
        "/file?repo=h%2Facme%2Falpha&path=src%2Fa.go",
        "/file?repo=h%2Facme%2Falpha&path=src%2Fnope.go",
        "/tree?repo=h%2Facme%2Falpha",
        "/repos",
        assets.css.as_str(),
        assets.js.as_str(),
        assets.icon.as_str(),
    ] {
        let a = o.get(target);
        let b = fetch(&d, "GET", target);
        assert_eq!(a.status, b.status, "{target}");
        assert_eq!(unmasked(&a.body), unmasked(&b.body), "{target}");
        for (n, _) in &a.headers {
            assert!(ALLOWED.contains(&n.as_str()), "{target}: {n}");
        }
        assert_eq!(
            a.header("content-security-policy"),
            b.header("content-security-policy"),
            "{target}"
        );
        assert_eq!(
            a.header("content-length"),
            Some(a.body.len().to_string().as_str())
        );
        let h = o.send("HEAD", target, &[], "");
        let hb = fetch(&d, "HEAD", target);
        assert_eq!(h.status, hb.status, "HEAD {target}");
        assert!(h.body.is_empty());
        assert_eq!(
            h.header("content-length"),
            hb.header("content-length"),
            "HEAD {target}"
        );
    }
    // A page is the same bytes twice (only the masked field differs).
    let x = o.get("/search?q=Needle");
    let y = o.get("/search?q=Needle");
    assert_eq!(unmasked(&x.raw), unmasked(&y.raw));
}

/// Test 16: a repository the principal cannot see and one that does not
/// exist give byte-identical answers.
#[test]
fn open_hidden_equals_absent() {
    let w = world();
    let o = open(&w);
    for (hidden, absent) in [
        (
            "/file?repo=h%2Facme%2Fhidden&path=src%2Fa.go",
            "/file?repo=h%2Facme%2Fnothere&path=src%2Fa.go",
        ),
        (
            "/tree?repo=h%2Facme%2Fhidden",
            "/tree?repo=h%2Facme%2Fnothere",
        ),
        (
            "/search?q=Needle&repo=h%2Facme%2Fhidden",
            "/search?q=Needle&repo=h%2Facme%2Fnothere",
        ),
    ] {
        let a = o.get(hidden);
        let b = o.get(absent);
        assert_eq!(a.status, b.status, "{hidden}");
        let headers = |r: &Resp| -> Vec<(String, String)> {
            r.headers
                .iter()
                .filter(|(n, _)| n != "content-length")
                .cloned()
                .collect()
        };
        assert_eq!(headers(&a), headers(&b), "{hidden}");
        let a = unmasked(&a.body)
            .replace("acme/hidden", "acme/REPO")
            .replace("acme%2Fhidden", "acme%2FREPO");
        let b = unmasked(&b.body)
            .replace("acme/nothere", "acme/REPO")
            .replace("acme%2Fnothere", "acme%2FREPO");
        assert_eq!(a, b, "{hidden}");
    }
}

/// The largest page a file view gives (2000 lines, every character
/// escaped) stays far below the cap.
#[test]
fn open_largest_page_is_far_below_the_cap() {
    let w = world();
    let o = open(&w);
    let mut largest = 0;
    for target in [
        "/file?repo=h%2Facme%2Falpha&path=big.txt",
        "/search?q=Needle",
        "/search?q=a&files=big.txt",
    ] {
        let a = o.get(target);
        assert_eq!(a.status, 200, "{target}: {}", a.text());
        println!("page {target}: {} bytes", a.body.len());
        largest = largest.max(a.body.len());
    }
    println!("largest page: {largest} bytes; cap {}", 32 << 20);
    assert!(largest * 4 <= 32 << 20, "{largest}");
}

/// Test 20: after the server restarts, the next page signs in again and is
/// served; eight requests at once make one new sign-in; a sign-out is not
/// sent twice.
#[test]
fn open_signs_in_again_after_a_restart() {
    let w = world();
    let o = open(&w);
    assert_eq!(o.get("/search?q=Needle").status, 200);
    assert_eq!(w.term.count("POST /login "), 1);
    w.restart(TOK);
    let a = o.get("/search?q=Needle");
    assert_eq!(a.status, 200);
    assert!(a.text().contains("Needle"));
    assert_eq!(w.term.count("POST /login "), 2);

    w.restart(TOK);
    let o = Arc::new(o);
    let gate = Arc::new(std::sync::Barrier::new(8));
    let hs: Vec<_> = (0..8)
        .map(|i| {
            let (o, gate) = (o.clone(), gate.clone());
            std::thread::spawn(move || {
                gate.wait();
                o.get(&format!("/search?q=Needle&n={i}")).status
            })
        })
        .collect();
    for h in hs {
        assert_eq!(h.join().unwrap(), 200);
    }
    assert_eq!(
        w.term.count("POST /login "),
        3,
        "one sign-in for eight pages"
    );

    // The server's session ends again; a sign-out is passed once and not
    // followed by a sign-in.
    w.restart(TOK);
    let a = o.logout("anything");
    assert_eq!(a.status, 200);
    assert!(a.titled("Signed out"));
    assert_eq!(w.term.count("POST /logout "), 1);
    assert_eq!(w.term.count("POST /login "), 3);
    assert_eq!(o.ended(), Some(Ended::SignedOut));
}

/// Test 21: a new token in the token file and on the server is picked up;
/// the old one is never sent again. A token file still being rewritten at
/// the first read is read again.
#[test]
fn open_follows_a_rotated_token() {
    let w = world();
    let o = open(&w);
    assert_eq!(o.get("/search?q=Needle").status, 200);
    let mark = w.term.plain.lock().unwrap().len();
    w.home.write_token(TOK2);
    w.restart(TOK2);
    let a = o.get("/search?q=Needle");
    assert_eq!(a.status, 200);
    let after = w.term.plain.lock().unwrap()[mark..].to_vec();
    let after = String::from_utf8_lossy(&after);
    assert!(!after.contains(TOK), "the old token was sent again");
    assert!(after.contains(TOK2));

    // Half written: empty now, whole 100 ms later.
    write_private(&w.home.token_file(), b"");
    w.restart(TOK3);
    let h = w.home.token_file();
    let (server, pin) = (w.home.server.clone(), w.home.pin.clone());
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        let text = format!(
            "{TOK3}\n{}\n",
            lanternfish_client::auth::binding_line(&server, &pin)
        );
        write_private(&h, text.as_bytes());
    });
    let a = o.get("/search?q=Needle");
    writer.join().unwrap();
    assert_eq!(a.status, 200, "{}", a.text());
}

/// A revoked token: the page says so, and the token appears nowhere the
/// browser sees (test 13's browser half).
#[test]
fn open_never_shows_the_token() {
    let w = world();
    let o = open(&w);
    let assets = lanternfish_server::web::asset_paths();
    for t in [
        "/",
        "/search?q=Needle",
        "/file?repo=h%2Facme%2Falpha&path=src%2Fa.go",
        "/repos",
        "/login",
        "/v1/whoami",
        assets.js.as_str(),
    ] {
        o.get(t);
    }
    w.restart("tokSomeoneElse0123456789ab");
    let a = o.get("/search?q=Needle");
    assert_eq!(a.status, 502);
    assert!(a.titled("Token refused"));
    let seen = o.seen.lock().unwrap().clone();
    let seen = String::from_utf8_lossy(&seen);
    assert!(!seen.contains(TOK));
    assert!(!seen.contains("__Host-lf_"));
    assert!(!seen.contains("Bearer"));
}

/// Test 22: a changed `client.toml` stops the session; nothing is sent
/// with the new values.
#[test]
fn open_stops_when_client_toml_changes() {
    let w = world();
    let o = open(&w);
    assert_eq!(o.get("/search?q=Needle").status, 200);
    let other_cert = loopback_cert();
    let other = terminator(&other_cert);
    other.swap_backend(&backend(&w.snap, TOK, &other.url()));
    w.home.write_toml(&other.url(), &pin_of(&other_cert));
    w.restart(TOK);
    let a = o.get("/search?q=Needle");
    assert_eq!(a.status, 502);
    assert!(a.titled("Setup changed"), "{}", a.text());
    assert!(other.plain.lock().unwrap().is_empty());
    assert_eq!(w.term.count("POST /login "), 1);
}

/// Test 23: another certificate on the server's address: nothing is sent
/// to it; once `client.toml` names the new pin, the page says the setup
/// changed.
#[test]
fn open_sends_nothing_to_another_certificate() {
    let w = world();
    let o = open(&w);
    assert_eq!(o.get("/search?q=Needle").status, 200);
    let other = loopback_cert();
    *w.term.config.lock().unwrap() = server_config(&other);
    let mark = w.term.plain.lock().unwrap().len();
    w.restart(TOK);
    let a = o.get("/search?q=Needle");
    assert_eq!(a.status, 502);
    assert!(
        a.titled("Not the server lfrg was set up for"),
        "{}",
        a.text()
    );
    assert_eq!(w.term.plain.lock().unwrap().len(), mark, "data reached it");
    w.home.write_toml(&w.home.server, &pin_of(&other));
    let a = o.get("/search?q=Needle");
    assert!(a.titled("Setup changed"), "{}", a.text());
    assert_eq!(w.term.plain.lock().unwrap().len(), mark);
}

// ------------------------------------------------------------ scripted servers

fn ok_head(body: &[u8], extra: &str) -> Vec<u8> {
    let mut b = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n{extra}\r\n",
        body.len()
    )
    .into_bytes();
    b.extend_from_slice(body);
    b
}

/// A scripted server with the sign-in form; `page` answers everything
/// else.
fn signing(page: impl Fn(&str) -> Script + Send + Sync + 'static) -> Scripted {
    scripted(move |head| {
        if head.starts_with("GET /login ") {
            let form = br#"<form method="post" action="/login"><input type="hidden" name="csrf" value="abc"><input name="token"></form>"#;
            return script(
                ok_head(form, "set-cookie: __Host-lf_login=p; Path=/; Secure\r\n"),
                End::Notify,
            );
        }
        if head.starts_with("POST /login ") {
            return script(
                b"HTTP/1.1 303 See Other\r\nlocation: /\r\nset-cookie: __Host-lf_session=s; Path=/; Secure\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_vec(),
                End::Notify,
            );
        }
        page(head)
    })
}

fn open_scripted(s: &Scripted, timeout: Duration, cap: u64) -> (Open, Home) {
    let h = home(&s.url(), &s.pin(), TOK);
    let sess = Session::new(h.env(), timeout).unwrap().with_max_body(cap);
    (open_with(sess), h)
}

/// A case: name, the answer's bytes, how it ends, the page title, the
/// reason word.
type Case = (&'static str, Vec<u8>, End, &'static str, &'static str);

/// Test 17 end to end: no byte of an answer whose end is not proven, or
/// that is cut or too large, reaches the browser, and never a 200.
#[test]
fn open_never_passes_a_partial_body() {
    let body: Vec<u8> = b"SERVERBODY".repeat(200);
    let cases: Vec<Case> = {
        let mut v = Vec::new();
        let mut push = |name: &'static str,
                        head: &str,
                        b: &[u8],
                        end: End,
                        title: &'static str,
                        why: &'static str| {
            let mut bytes = head.as_bytes().to_vec();
            bytes.extend_from_slice(b);
            v.push((name, bytes, end, title, why));
        };
        let chunk = b"a\r\nSERVERBODY\r\n";
        let big = b"SERVERBODY".repeat(300);
        push(
            "(a)",
            "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\n\r\n",
            &body,
            End::Notify,
            "Answer not passed",
            "malformed",
        );
        push(
            "(b)",
            "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\n\r\n",
            &body[..700],
            End::NoNotify,
            "Answer not passed",
            "malformed",
        );
        push(
            "(c)",
            "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n",
            chunk,
            End::Notify,
            "Server not reachable",
            "cut off",
        );
        push(
            "(d)",
            "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n",
            chunk,
            End::NoNotify,
            "Server not reachable",
            "cut off",
        );
        push(
            "(e)",
            "HTTP/1.1 200 OK\r\ncontent-length: 2400\r\n\r\n",
            &body,
            End::Notify,
            "Server not reachable",
            "cut off",
        );
        push(
            "(f)",
            "HTTP/1.1 200 OK\r\ncontent-length: 2400\r\n\r\n",
            &body,
            End::NoNotify,
            "Server not reachable",
            "cut off",
        );
        push(
            "(g)",
            "HTTP/1.1 200 OK\r\ncontent-length: 10\r\ntransfer-encoding: chunked\r\n\r\n",
            b"a\r\nSERVERBODY\r\n0\r\n\r\n",
            End::Notify,
            "Answer not passed",
            "malformed",
        );
        push(
            "(h)",
            "HTTP/1.1 200 OK\r\ncontent-length: 2000\r\ncontent-length: 2000\r\n\r\n",
            &body,
            End::Notify,
            "Answer not passed",
            "malformed",
        );
        push(
            "(i)",
            "HTTP/1.1 200 OK\r\ncontent-length: 12abc\r\n\r\n",
            &body,
            End::Notify,
            "Answer not passed",
            "malformed",
        );
        push(
            "(j)",
            "HTTP/1.1 200 OK\r\ncontent-length: 3000\r\n\r\n",
            &big,
            End::Notify,
            "Page too large",
            "",
        );
        push(
            "(l)",
            "HTTP/1.0 200 OK\r\ntransfer-encoding: chunked\r\n\r\n",
            chunk,
            End::NoNotify,
            "Answer not passed",
            "malformed",
        );
        v
    };
    let table: Arc<Vec<Case>> = Arc::new(cases);
    let t2 = table.clone();
    let s = signing(move |head| {
        for (name, bytes, end, _, _) in t2.iter() {
            if head.starts_with(&format!("GET /search?case={name} ")) {
                return script(bytes.clone(), *end);
            }
        }
        if head.starts_with("GET /search?case=k204 ") {
            return script(
                b"HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n".to_vec(),
                End::Notify,
            );
        }
        if head.starts_with("GET /search?case=k304 ") {
            return script(
                b"HTTP/1.1 304 Not Modified\r\netag: \"e\"\r\nconnection: close\r\n\r\n".to_vec(),
                End::Notify,
            );
        }
        if head.starts_with("HEAD /search?case=khead ") {
            return script(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/html\r\nconnection: close\r\n\r\n".to_vec(),
                End::Notify,
            );
        }
        script(ok_head(b"ok", ""), End::Notify)
    });
    let (o, _h) = open_scripted(&s, Duration::from_secs(10), 2500);
    let mut wrong = Vec::new();
    for (name, _, _, title, why) in table.iter() {
        let a = o.get(&format!("/search?case={name}"));
        let fine = a.status != 200
            && a.titled(title)
            && a.text().contains(why)
            && !a.text().contains("SERVERBODY");
        if !fine {
            wrong.push(format!("{name}: {} {}", a.status, a.text()));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert_eq!(o.get("/search?case=k204").status, 204);
    assert_eq!(o.get("/search?case=k304").status, 304);
    let h = o.send("HEAD", "/search?case=khead", &[], "");
    assert_eq!(h.status, 200);
    assert!(h.header("content-length").is_none());
}

/// Test 18: a server that never finishes its answer gives the timeout
/// page.
#[test]
fn open_times_out_whole() {
    let s = signing(|head| {
        if head.starts_with("GET /search") {
            return script(
                b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\nSERVERBODY".to_vec(),
                End::Hang,
            );
        }
        script(ok_head(b"ok", ""), End::Notify)
    });
    let (o, _h) = open_scripted(&s, Duration::from_secs(2), 32 << 20);
    let a = o.get("/search?q=x");
    assert_eq!(a.status, 504);
    assert!(a.titled("No answer in time"));
    assert!(!a.text().contains("SERVERBODY"));
}

/// Test 24 (the session's part): an unpinned `client.toml` sends no
/// request at all; a server that signs browsers in elsewhere is refused.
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
    match Session::new(h.env(), Duration::from_secs(5)) {
        Err(StartError::Unpinned(s)) => assert_eq!(s, url),
        other => panic!("{other:?}"),
    }
    std::thread::sleep(Duration::from_millis(100));
    assert!(l.accept().is_err(), "a request was sent");

    let s = scripted(|head| {
        if head.starts_with("GET /login ") {
            return script(
                b"HTTP/1.1 303 See Other\r\nlocation: https://idp.example/authorize?client_id=x\r\ncontent-length: 0\r\n\r\n".to_vec(),
                End::Notify,
            );
        }
        script(
            b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n".to_vec(),
            End::Notify,
        )
    });
    let h = home(&s.url(), &s.pin(), TOK);
    let sess = Session::new(h.env(), Duration::from_secs(5)).unwrap();
    assert_eq!(sess.sign_in(), Err(StartError::Oidc));
    assert!(
        !s.heads
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.starts_with("POST "))
    );
}
