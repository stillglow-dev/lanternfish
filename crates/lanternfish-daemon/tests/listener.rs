//! The daemon's accept loop (`deploy.md` §3.1–§3.2, threat model G1 and
//! G2): connection cap, header-read, request and idle timeouts, the body
//! limit, and in-process TLS (rustls on ring) with its config checks and
//! the TLS `healthcheck` probe. Small limits keep each case under a few
//! seconds; the asserted bounds are wide because tests run in parallel.

#[path = "listener/large_requests.rs"]
mod large_requests;
#[path = "listener/mcp_timeout.rs"]
mod mcp_timeout;
#[path = "../../lanternfish-server/tests/support/ticks.rs"]
mod ticks;
mod tls_util;
#[path = "listener/unread.rs"]
mod unread;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{Request, State};
use axum::routing::{get, post};
use lanternfish_daemon::config::TlsConfig;
use lanternfish_daemon::listen::{self, Limits, Listener};
use lanternfish_daemon::tls;
use rustls::pki_types::ServerName;
use ticks::Ticks;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Clone, Default)]
struct St {
    cancelled: Arc<AtomicBool>,
}

struct SetOnDrop(Arc<AtomicBool>);
impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

async fn slow(State(st): State<St>) -> &'static str {
    let _g = SetOnDrop(st.cancelled.clone());
    tokio::time::sleep(Duration::from_secs(30)).await;
    "late"
}

/// How long `/pause` takes to answer.
const PAUSE: Duration = Duration::from_secs(5);

async fn pause() -> &'static str {
    tokio::time::sleep(PAUSE).await;
    "done"
}

async fn echo(req: Request) -> (axum::http::StatusCode, String) {
    match axum::body::to_bytes(req.into_body(), 1024).await {
        Ok(b) => (axum::http::StatusCode::OK, b.len().to_string()),
        Err(_) => (
            axum::http::StatusCode::PAYLOAD_TOO_LARGE,
            "router cap".into(),
        ),
    }
}

fn app(st: St) -> Router {
    Router::new()
        .route("/fast", get(|| async { "ok" }))
        .route("/healthz", get(|| async { "ok" }))
        .route("/slow", get(slow))
        .route("/pause", get(pause))
        .route("/echo", post(echo))
        .route("/big", get(|| async { vec![b'x'; BIG] }))
        .with_state(st)
}

/// The `/big` response: far more than the socket buffers hold.
const BIG: usize = 16 << 20;

fn limits(cap: usize, header_ms: u64, request_ms: u64, idle_ms: u64) -> Limits {
    Limits {
        max_connections: cap,
        header_read_timeout: Duration::from_millis(header_ms),
        request_timeout: Duration::from_millis(request_ms),
        idle_timeout: Duration::from_millis(idle_ms),
        max_request_bytes: 1024,
        max_connection_age: Duration::from_secs(60),
    }
}

struct Server {
    addr: SocketAddr,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl Server {
    async fn stop(mut self) {
        let _ = self.stop.take().unwrap().send(());
        tokio::time::timeout(Duration::from_secs(10), self.task)
            .await
            .expect("graceful shutdown")
            .unwrap();
    }
}

async fn start(l: Limits, tls: Option<Arc<rustls::ServerConfig>>, st: St) -> Server {
    start_router(l, tls, app(st)).await
}

async fn start_router(l: Limits, tls: Option<Arc<rustls::ServerConfig>>, app: Router) -> Server {
    let tcp = listen::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    start_on(tcp, l, tls, app)
}

fn start_on(
    tcp: listen::Bound,
    l: Limits,
    tls: Option<Arc<rustls::ServerConfig>>,
    app: Router,
) -> Server {
    let addr = tcp.local_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(listen::serve(
        Listener {
            name: "test",
            tcp,
            app,
            limits: l,
            tls,
        },
        async {
            let _ = rx.await;
        },
    ));
    Server {
        addr,
        stop: Some(tx),
        task,
    }
}

/// `f`, if it is done within `d` as [`Ticks`] counts it: while the machine
/// does not run this process, the count stands still. So a limit can be
/// close to the timeout it checks, and a late one shows.
///
/// The limit is kept by a thread and not by a timer of this runtime, which
/// also runs the server. A server that blocks a worker can stop all timers;
/// one set here would be late as well, or would start them again by waking
/// another worker, and so hide the fault.
async fn within<F: Future>(d: Duration, f: F) -> Option<F::Output> {
    let ticks = Arc::new(Ticks::start());
    let (past, is_past) = tokio::sync::oneshot::channel();
    let count = ticks.clone();
    std::thread::spawn(move || {
        while count.elapsed() < d {
            if past.is_closed() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = past.send(());
    });
    let r = tokio::select! {
        biased;
        r = f => Some(r),
        _ = is_past => None,
    };
    r.filter(|_| ticks.elapsed() < d)
}

/// Read until EOF, error or `limit` (as [`Ticks`] counts it);
/// `(bytes, closed)`.
async fn read_all<S: AsyncRead + Unpin>(s: &mut S, limit: Duration) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    let closed = within(limit, async {
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = s.read(&mut buf).await {
            out.extend_from_slice(&buf[..n]);
        }
    })
    .await
    .is_some();
    (out, closed)
}

/// Connect, send `req` and read until EOF or error, all within `limit` (as
/// [`Ticks`] counts it); `(bytes, closed)`. Connecting is counted too: the
/// runtime that a server may block also completes the client's connect.
async fn exchange(addr: SocketAddr, req: &[u8], limit: Duration) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    let closed = within(limit, async {
        let mut c = TcpStream::connect(addr).await.unwrap();
        c.write_all(req).await.unwrap();
        let _ = c.read_to_end(&mut out).await;
    })
    .await
    .is_some();
    (out, closed)
}

/// Connect, send `req` and read the first bytes of the answer, all within
/// `limit`; the connection stays open.
async fn first_answer(addr: SocketAddr, req: &[u8], limit: Duration) -> (TcpStream, Vec<u8>) {
    within(limit, async {
        let mut c = TcpStream::connect(addr).await.unwrap();
        c.write_all(req).await.unwrap();
        let mut buf = vec![0u8; 4096];
        let n = c.read(&mut buf).await.unwrap();
        buf.truncate(n);
        (c, buf)
    })
    .await
    .expect("no answer in time")
}

fn get_req(path: &str, close: bool) -> Vec<u8> {
    format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{}\r\n",
        if close { "Connection: close\r\n" } else { "" }
    )
    .into_bytes()
}

fn status(raw: &[u8]) -> Option<u16> {
    let s = std::str::from_utf8(raw).ok()?;
    s.split(' ').nth(1)?.parse().ok()
}

async fn roundtrip<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S, req: &[u8]) -> Vec<u8> {
    s.write_all(req).await.unwrap();
    s.flush().await.unwrap();
    let (got, closed) = read_all(s, Duration::from_secs(10)).await;
    assert!(closed, "no whole answer in time: {got:?}");
    got
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_connections_are_closed_by_the_header_read_timeout() {
    let srv = start(limits(16, 400, 5_000, 10_000), None, St::default()).await;
    // A connection that never sends a byte.
    let t = Instant::now();
    let mut idle = TcpStream::connect(srv.addr).await.unwrap();
    let (got, closed) = read_all(&mut idle, Duration::from_secs(5)).await;
    assert!(closed, "a silent connection stayed open");
    assert_ne!(status(&got), Some(200));
    let e = t.elapsed();
    assert!(
        e >= Duration::from_millis(300) && e < Duration::from_secs(4),
        "{e:?}"
    );

    // Slowloris: a header line every 100 ms never completes the head.
    let t = Instant::now();
    let s = TcpStream::connect(srv.addr).await.unwrap();
    let (mut r, mut w) = s.into_split();
    let trickle = tokio::spawn(async move {
        let _ = w.write_all(b"GET /fast HTTP/1.1\r\nHost: x\r\n").await;
        for _ in 0..80 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if w.write_all(b"X-Trickle: 1\r\n").await.is_err() {
                break;
            }
        }
    });
    let (got, closed) = read_all(&mut r, Duration::from_secs(6)).await;
    assert!(
        closed,
        "a trickling client held the connection past the header timeout"
    );
    assert_ne!(status(&got), Some(200));
    let e = t.elapsed();
    assert!(e < Duration::from_secs(4), "{e:?}");
    trickle.abort();
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn over_the_cap_waits_in_the_backlog_and_is_served_later() {
    let srv = start(limits(2, 8_000, 9_000, 10_000), None, St::default()).await;
    let h1 = TcpStream::connect(srv.addr).await.unwrap();
    let _h2 = TcpStream::connect(srv.addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    // The third connects (kernel backlog) but is not served.
    let mut c3 = TcpStream::connect(srv.addr).await.unwrap();
    c3.write_all(&get_req("/fast", true)).await.unwrap();
    let (got, closed) = read_all(&mut c3, Duration::from_millis(800)).await;
    assert!(got.is_empty() && !closed, "served over the cap: {got:?}");
    // A slot frees: the waiting connection is accepted and answered.
    drop(h1);
    let (got, _) = read_all(&mut c3, Duration::from_secs(5)).await;
    assert_eq!(status(&got), Some(200), "{}", String::from_utf8_lossy(&got));
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_request_timeout_answers_503_and_cancels_the_handler() {
    let st = St::default();
    let srv = start(limits(16, 300, 600, 10_000), None, st.clone()).await;
    let mut c = TcpStream::connect(srv.addr).await.unwrap();
    let t = Instant::now();
    let got = roundtrip(&mut c, &get_req("/slow", true)).await;
    assert_eq!(status(&got), Some(503), "{}", String::from_utf8_lossy(&got));
    assert!(String::from_utf8_lossy(&got).contains("\"code\":\"timeout\""));
    assert!(t.elapsed() < Duration::from_secs(5));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !st.cancelled.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "the handler was not dropped");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bodies_over_the_limit_are_refused() {
    let srv = start(limits(16, 2_000, 5_000, 10_000), None, St::default()).await;
    // A declared length over the limit: 413 before the router runs.
    let mut c = TcpStream::connect(srv.addr).await.unwrap();
    let mut req = b"POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 2048\r\n\r\n".to_vec();
    req.extend(vec![b'a'; 2048]);
    let got = roundtrip(&mut c, &req).await;
    assert_eq!(status(&got), Some(413), "{}", String::from_utf8_lossy(&got));
    assert!(String::from_utf8_lossy(&got).contains("\"code\":\"cap\""));
    // Under the limit: served.
    let mut c = TcpStream::connect(srv.addr).await.unwrap();
    let mut req =
        b"POST /echo HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: 512\r\n\r\n"
            .to_vec();
    req.extend(vec![b'a'; 512]);
    let got = roundtrip(&mut c, &req).await;
    assert_eq!(status(&got), Some(200));
    assert!(got.ends_with(b"512"));
    // Chunked (no declared length): the router's own limit applies.
    let mut c = TcpStream::connect(srv.addr).await.unwrap();
    let mut req = b"POST /echo HTTP/1.1\r\nHost: x\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n800\r\n".to_vec();
    req.extend(vec![b'a'; 2048]);
    req.extend(b"\r\n0\r\n\r\n");
    let got = roundtrip(&mut c, &req).await;
    assert_eq!(status(&got), Some(413));
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_keep_alive_is_closed_but_a_request_in_flight_is_not() {
    // The header-read timeout (and the connection age, 60 s) lie past every
    // wait below: only the idle timeout can close the connection in time.
    // Each limit is on the whole wait, the timeout included: a long timeout
    // with a margin after it would hide a runtime that stood still meanwhile.
    const IDLE: Duration = Duration::from_millis(1_500);
    let l = limits(16, 120_000, 30_000, IDLE.as_millis() as u64);
    let srv = start(l, None, St::default()).await;
    // More than three times the idle timeout in the handler: not cut, by
    // the timeout itself or by a multiple of it up to three.
    const { assert!(PAUSE.as_millis() > 3 * IDLE.as_millis()) };
    let limit = PAUSE + Duration::from_secs(2);
    let (mut c, got) = first_answer(srv.addr, &get_req("/pause", false), limit).await;
    assert_eq!(status(&got), Some(200));
    // Then idle on the kept-alive connection: closed by the idle timeout.
    let (_, closed) = read_all(&mut c, Duration::from_secs(3)).await;
    assert!(closed, "idle keep-alive connection stayed open");
    srv.stop().await;
}

fn tls_cfg(p: &tls_util::Pki, mtls: bool) -> TlsConfig {
    TlsConfig {
        cert_file: p.cert.clone(),
        key_file: p.key.clone(),
        client_ca_file: mtls.then(|| p.ca.clone()),
    }
}

async fn tls_connect(
    addr: SocketAddr,
    cfg: Arc<rustls::ClientConfig>,
) -> std::io::Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let tcp = TcpStream::connect(addr).await?;
    tokio_rustls::TlsConnector::from(cfg)
        .connect(ServerName::try_from("127.0.0.1").unwrap(), tcp)
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn https_handshake_query_and_plaintext_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let p = tls_util::pki(dir.path(), &["127.0.0.1", "search.example.test"]);
    let server = tls::server_config(&tls_cfg(&p, false)).unwrap();
    // Time enough for the handshakes on a busy machine.
    let l = limits(16, 5_000, 120_000, 120_000);
    let srv = start(l, Some(server.clone()), St::default()).await;

    // HTTPS with the test CA; ALPN offers h2 too and gets http/1.1.
    let mut cc = (*tls_util::client_config(&p.ca, None)).clone();
    cc.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let mut s = tls_connect(srv.addr, Arc::new(cc)).await.unwrap();
    assert_eq!(s.get_ref().1.alpn_protocol(), Some(&b"http/1.1"[..]));
    assert_eq!(
        s.get_ref().1.protocol_version(),
        Some(rustls::ProtocolVersion::TLSv1_3)
    );
    let got = roundtrip(&mut s, &get_req("/fast", true)).await;
    assert_eq!(status(&got), Some(200));
    assert!(got.ends_with(b"ok"));

    // A client that does not trust the CA: no session.
    let wrong = tls_util::client_config(&p.other_ca, None);
    assert!(tls_connect(srv.addr, wrong).await.is_err());

    srv.stop().await;

    // From here on a header-read timeout that the limits on the whole waits
    // leave far behind, so that they show a stalled runtime too. The other
    // timeouts lie past the waits: only this one can end them in time.
    let l = limits(16, 1_500, 120_000, 120_000);
    let srv = start(l, Some(server), St::default()).await;

    // Plaintext HTTP to the TLS port: never a 200.
    let (got, closed) = exchange(srv.addr, &get_req("/fast", true), Duration::from_secs(4)).await;
    assert!(closed);
    assert!(!String::from_utf8_lossy(&got).contains(" 200"), "{got:?}");

    // A stalled handshake is closed by the header-read timeout. It comes
    // right after another connection, on the same server: on an idle one, a
    // single blocked worker does not stop the timers.
    let (_, closed) = exchange(srv.addr, b"", Duration::from_secs(4)).await;
    assert!(closed, "a stalled handshake stayed open");
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mtls_requires_a_client_certificate() {
    let dir = tempfile::tempdir().unwrap();
    let p = tls_util::pki(dir.path(), &["127.0.0.1"]);
    let server = tls::server_config(&tls_cfg(&p, true)).unwrap();
    let srv = start(
        limits(16, 1_000, 5_000, 10_000),
        Some(server),
        St::default(),
    )
    .await;
    // No client certificate: the handshake or the first exchange fails.
    let anon = tls_util::client_config(&p.ca, None);
    let refused = match tls_connect(srv.addr, anon).await {
        Err(_) => true,
        Ok(mut s) => {
            let _ = s.write_all(&get_req("/fast", true)).await;
            let (got, _) = read_all(&mut s, Duration::from_secs(5)).await;
            status(&got) != Some(200)
        }
    };
    assert!(refused, "served a client without a certificate");
    let with = tls_util::client_config(&p.ca, Some((&p.client_cert, &p.client_key)));
    let mut s = tls_connect(srv.addr, with).await.unwrap();
    let got = roundtrip(&mut s, &get_req("/fast", true)).await;
    assert_eq!(status(&got), Some(200));
    srv.stop().await;
}

#[test]
fn tls_material_is_checked_before_serving() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let p = tls_util::pki(dir.path(), &["127.0.0.1"]);
    let err = |t: &TlsConfig| format!("{:#}", tls::server_config(t).unwrap_err());
    tls::server_config(&tls_cfg(&p, false)).unwrap();
    tls::server_config(&tls_cfg(&p, true)).unwrap();
    // A key that is not the leaf's.
    let mut t = tls_cfg(&p, false);
    t.key_file = p.other_key.clone();
    assert!(err(&t).contains("does not match"), "{}", err(&t));
    // A readable key file.
    let loose = dir.path().join("loose.key");
    std::fs::copy(&p.key, &loose).unwrap();
    std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o644)).unwrap();
    let mut t = tls_cfg(&p, false);
    t.key_file = loose;
    assert!(err(&t).contains("0600"), "{}", err(&t));
    // A group-writable certificate or CA file.
    for which in ["cert", "ca"] {
        let w = dir.path().join(format!("{which}-w.pem"));
        std::fs::copy(if which == "cert" { &p.cert } else { &p.ca }, &w).unwrap();
        std::fs::set_permissions(&w, std::fs::Permissions::from_mode(0o664)).unwrap();
        let mut t = tls_cfg(&p, which == "ca");
        if which == "cert" {
            t.cert_file = w;
        } else {
            t.client_ca_file = Some(w);
        }
        assert!(err(&t).contains("writable"), "{}", err(&t));
    }
    // Not PEM, no certificate, a relative path, a missing file.
    let junk = dir.path().join("junk.pem");
    std::fs::write(&junk, "not a certificate\n").unwrap();
    let mut t = tls_cfg(&p, false);
    t.cert_file = junk.clone();
    assert!(err(&t).contains("no PEM certificate"), "{}", err(&t));
    let mut t = tls_cfg(&p, false);
    t.key_file = p.cert.clone();
    std::fs::set_permissions(&p.cert, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(err(&t).contains("no PEM private key"), "{}", err(&t));
    std::fs::set_permissions(&p.cert, std::fs::Permissions::from_mode(0o644)).unwrap();
    let mut t = tls_cfg(&p, false);
    t.cert_file = "server.pem".into();
    assert!(err(&t).contains("absolute"), "{}", err(&t));
    let mut t = tls_cfg(&p, false);
    t.cert_file = dir.path().join("missing.pem");
    assert!(tls::server_config(&t).is_err());
    // The key's bytes never appear in an error.
    let key = std::fs::read_to_string(&p.key).unwrap();
    let body: String = key.lines().nth(1).unwrap().to_string();
    let mut t = tls_cfg(&p, false);
    t.cert_file = p.key.clone();
    std::fs::set_permissions(&p.key, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(!err(&t).contains(&body));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn healthcheck_probes_a_tls_operator_listener_by_pinned_leaf() {
    let dir = tempfile::tempdir().unwrap();
    let p = tls_util::pki(&dir.path().join("a"), &["127.0.0.1"]);
    let q = tls_util::pki(&dir.path().join("b"), &["127.0.0.1"]);
    let server = tls::server_config(&tls_cfg(&p, false)).unwrap();
    let srv = start(limits(4, 1_000, 5_000, 10_000), Some(server), St::default()).await;
    let addr = srv.addr;
    let pinned = tls::pinned_client_config(&tls_cfg(&p, false)).unwrap();
    let other = tls::pinned_client_config(&tls_cfg(&q, false)).unwrap();
    let (ok, wrong, plain) = tokio::task::spawn_blocking(move || {
        let t = Duration::from_secs(3);
        (
            lanternfish_daemon::ops::probe_healthz_with(addr, t, Some(pinned)),
            lanternfish_daemon::ops::probe_healthz_with(addr, t, Some(other)),
            lanternfish_daemon::ops::probe_healthz(addr, t),
        )
    })
    .await
    .unwrap();
    ok.unwrap();
    assert!(wrong.is_err(), "another certificate was accepted");
    assert!(
        plain.is_err(),
        "plaintext probe of a TLS listener succeeded"
    );
    // Under mTLS the probe cannot present a certificate: refused up front.
    assert!(tls::pinned_client_config(&tls_cfg(&p, true)).is_err());
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kept_alive_connection_waits_at_most_the_header_read_timeout() {
    // hyper arms the header-read timer while it waits for the next request
    // head, so with header < idle a kept-alive connection closes at the
    // header-read timeout.
    // The idle timeout (and the connection age, 60 s) lie past every wait
    // below: only the header-read timeout can close the connection in time.
    const HEADER: Duration = Duration::from_millis(1_500);
    let l = limits(16, HEADER.as_millis() as u64, 5_000, 120_000);
    let srv = start(l, None, St::default()).await;
    let (mut c, got) =
        first_answer(srv.addr, &get_req("/fast", false), Duration::from_secs(3)).await;
    assert_eq!(status(&got), Some(200));
    // Far under hyper's own default (30 s), so a configured timeout that is
    // not applied shows too.
    let (_, closed) = read_all(&mut c, Duration::from_secs(3)).await;
    assert!(closed, "the kept-alive connection stayed open");
    srv.stop().await;
}

/// Keep one connection busy with an unauthenticated `/healthz` every
/// 200 ms (well inside the header-read and idle timeouts), reconnecting
/// whenever the server closes it. Returns how often it was closed.
async fn pin(addr: SocketAddr, stop: Arc<AtomicBool>) -> usize {
    let mut closed = 0;
    while !stop.load(Ordering::SeqCst) {
        let Ok(mut c) = TcpStream::connect(addr).await else {
            continue;
        };
        let mut buf = vec![0u8; 4096];
        loop {
            if stop.load(Ordering::SeqCst) {
                return closed;
            }
            if c.write_all(&get_req("/healthz", false)).await.is_err() {
                break;
            }
            match tokio::time::timeout(Duration::from_secs(10), c.read(&mut buf)).await {
                Ok(Ok(n)) if n > 0 => {
                    let head = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                    if head.contains("connection: close") {
                        break;
                    }
                }
                _ => break,
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        closed += 1;
    }
    closed
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn kept_alive_clients_cannot_pin_every_slot_past_the_connection_age() {
    // Two slots, each pinned by a client that keeps its connection busy
    // with cheap requests: every per-request timeout keeps restarting, so
    // only the connection age frees a slot for the client in the backlog.
    let mut l = limits(2, 400, 5_000, 600);
    l.max_connection_age = Duration::from_millis(1_500);
    let srv = start(l, None, St::default()).await;
    let stop = Arc::new(AtomicBool::new(false));
    let pinners: Vec<_> = (0..2)
        .map(|_| tokio::spawn(pin(srv.addr, stop.clone())))
        .collect();
    tokio::time::sleep(Duration::from_millis(400)).await;
    let t = Instant::now();
    let mut victim = TcpStream::connect(srv.addr).await.unwrap();
    victim.write_all(&get_req("/healthz", true)).await.unwrap();
    let (raw, _) = read_all(&mut victim, Duration::from_secs(8)).await;
    let waited = t.elapsed();
    // Long enough for a pinner to notice the close that freed the slot.
    tokio::time::sleep(Duration::from_millis(800)).await;
    stop.store(true, Ordering::SeqCst);
    let mut closes = 0;
    for p in pinners {
        closes += p.await.unwrap();
    }
    assert_eq!(status(&raw), Some(200), "victim starved for {waited:?}");
    assert!(waited < Duration::from_secs(5), "{waited:?}");
    assert!(closes >= 1, "no pinned connection was closed");
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_reader_is_dropped_after_the_connection_age_limits() {
    // A client reading a big response a little at a time keeps the idle
    // deadline moving; the hard limit (age + request + idle) still drops
    // it, and the response is visibly cut short.
    let mut l = limits(4, 1_000, 500, 600);
    l.max_connection_age = Duration::from_millis(500);
    let srv = start(l, None, St::default()).await;
    let mut c = TcpStream::connect(srv.addr).await.unwrap();
    c.write_all(&get_req("/big", false)).await.unwrap();
    // Read steadily but slowly (about 1 MB/s: the whole body would take
    // far longer than the 1.6 s hard limit), so every write makes progress
    // and the idle deadline never passes.
    let t = Instant::now();
    let mut got = 0usize;
    let mut buf = vec![0u8; 64 << 10];
    let mut closed = false;
    while t.elapsed() < Duration::from_secs(3) {
        match tokio::time::timeout(Duration::from_secs(5), c.read(&mut buf[..48 << 10])).await {
            Ok(Ok(0)) | Ok(Err(_)) => {
                closed = true;
                break;
            }
            Ok(Ok(n)) => got += n,
            Err(_) => break,
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Then drain what the kernel buffered: a dropped connection ends in
    // EOF short of the whole body; a live one would deliver all of it.
    if !closed {
        let (rest, eof) = read_all(&mut c, Duration::from_secs(5)).await;
        got += rest.len();
        closed = eof;
    }
    assert!(
        closed,
        "slow reader still connected after {:?}",
        t.elapsed()
    );
    assert!(got < BIG, "the whole response arrived ({got} bytes)");
    srv.stop().await;
}
