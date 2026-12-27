//! Replies the client does not read: what the kernel holds of them is small,
//! the rest stays with the reply (which counts it), and a connection keeps
//! its place until the kernel holds nothing of it.

use super::*;

use axum::body::Bytes;
use tokio::net::TcpSocket;

/// More than the kernel may hold of one connection.
const LARGE: usize = 1 << 20;
/// The kernel takes all of it at once, and more than the client's side
/// holds: that is up to some 520 KiB on macOS, whatever the client asks for.
const SMALL: usize = if cfg!(target_vendor = "apple") {
    600 << 10
} else {
    150 << 10
};

struct Body(
    Vec<u8>,
    #[expect(dead_code, reason = "tells of the drop")] SetOnDrop,
);

impl AsRef<[u8]> for Body {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

/// `/reply/{bytes}`, and whether a reply was let go.
fn replies() -> (Router, Arc<AtomicBool>) {
    let gone = Arc::new(AtomicBool::new(false));
    let g = gone.clone();
    let reply = move |axum::extract::Path(n): axum::extract::Path<usize>| {
        let g = SetOnDrop(g.clone());
        async move { axum::body::Body::from(Bytes::from_owner(Body(vec![b'x'; n], g))) }
    };
    let app = Router::new()
        .route("/reply/{bytes}", get(reply))
        .route("/fast", get(|| async { "ok" }));
    (app, gone)
}

/// A client that takes little before it reads.
async fn connect(addr: SocketAddr) -> TcpStream {
    let s = if addr.is_ipv6() {
        TcpSocket::new_v6().unwrap()
    } else {
        TcpSocket::new_v4().unwrap()
    };
    s.set_recv_buffer_size(4096).unwrap();
    s.connect(addr).await.unwrap()
}

/// The reply is not let go while its client reads nothing, and is whole
/// when it reads.
async fn stays_until_read<S: AsyncRead + AsyncWrite + Unpin>(mut s: S, gone: &AtomicBool) {
    let req = get_req(&format!("/reply/{LARGE}"), true);
    s.write_all(&req).await.unwrap();
    s.flush().await.unwrap();
    let mut head = [0u8; 12];
    s.read_exact(&mut head).await.unwrap();
    assert_eq!(status(&head), Some(200));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !gone.swap(false, Ordering::SeqCst),
        "the kernel took a whole reply that nobody reads"
    );
    let (rest, closed) = read_all(&mut s, Duration::from_secs(20)).await;
    assert!(closed && rest.iter().filter(|b| **b == b'x').count() >= LARGE);
    let until = Instant::now() + Duration::from_secs(5);
    while !gone.swap(false, Ordering::SeqCst) {
        assert!(Instant::now() < until, "a reply that was read is held");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_kernel_holds_little_of_an_unread_reply() {
    let l = limits(16, 20_000, 20_000, 20_000);
    for ip in ["127.0.0.1:0", "[::1]:0"] {
        let tcp = match listen::bind(ip.parse().unwrap()) {
            Ok(t) => t,
            // A machine without IPv6: said in the words that the gate counts
            // as a skipped test.
            Err(e) if ip.starts_with('[') => {
                eprintln!("skipped: IPv6, no listener on ::1: {e}");
                continue;
            }
            Err(e) => panic!("{e}"),
        };
        let (app, gone) = replies();
        let srv = start_on(tcp, l.clone(), None, app);
        stays_until_read(connect(srv.addr).await, &gone).await;
        srv.stop().await;
    }
    let dir = tempfile::tempdir().unwrap();
    let p = tls_util::pki(dir.path(), &["127.0.0.1"]);
    let (app, gone) = replies();
    let server = tls::server_config(&tls_cfg(&p, false)).unwrap();
    let srv = start_router(l, Some(server), app).await;
    let s = tokio_rustls::TlsConnector::from(tls_util::client_config(&p.ca, None))
        .connect(
            ServerName::try_from("127.0.0.1").unwrap(),
            connect(srv.addr).await,
        )
        .await
        .unwrap();
    stays_until_read(s, &gone).await;
    srv.stop().await;
}

/// The server closes a connection whose client has not read: the place is
/// free only when the kernel holds nothing more, and that has a limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_closed_connection_keeps_its_place_while_the_kernel_holds_data() {
    let srv = start_router(limits(1, 1_000, 5_000, 1_500), None, replies().0).await;
    let t = Instant::now();
    let mut unread = connect(srv.addr).await;
    unread
        .write_all(&get_req(&format!("/reply/{SMALL}"), false))
        .await
        .unwrap();
    let mut head = [0u8; 12];
    unread.read_exact(&mut head).await.unwrap();
    assert_eq!(status(&head), Some(200));
    // The header-read timeout closes it after 1 s; 1.5 s more pass.
    let mut next = TcpStream::connect(srv.addr).await.unwrap();
    let got = roundtrip(&mut next, &get_req("/fast", true)).await;
    assert_eq!(status(&got), Some(200));
    let waited = t.elapsed();
    assert!(
        waited >= Duration::from_millis(2_300) && waited < Duration::from_secs(8),
        "{waited:?}"
    );
    // What the kernel still had is gone.
    let (rest, closed) = read_all(&mut unread, Duration::from_secs(10)).await;
    assert!(closed && rest.len() < SMALL, "{} bytes", rest.len());
    srv.stop().await;
}

/// A client that reads late, after the server closed, gets all of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_closed_connection_still_delivers() {
    let srv = start_router(limits(1, 300, 5_000, 20_000), None, replies().0).await;
    let mut c = connect(srv.addr).await;
    c.write_all(&get_req(&format!("/reply/{SMALL}"), false))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    let (got, closed) = read_all(&mut c, Duration::from_secs(10)).await;
    assert!(closed && got.len() > SMALL, "{} bytes", got.len());
    // Its place is free at once, long before the limit.
    let t = Instant::now();
    let mut next = TcpStream::connect(srv.addr).await.unwrap();
    let got = roundtrip(&mut next, &get_req("/fast", true)).await;
    assert_eq!(status(&got), Some(200));
    assert!(t.elapsed() < Duration::from_secs(8), "{:?}", t.elapsed());
    srv.stop().await;
}

/// Nor does a client that went away without reading keep a place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_left_keeps_no_place() {
    let srv = start_router(limits(1, 20_000, 20_000, 20_000), None, replies().0).await;
    let mut c = connect(srv.addr).await;
    c.write_all(&get_req(&format!("/reply/{SMALL}"), false))
        .await
        .unwrap();
    let mut head = [0u8; 12];
    c.read_exact(&mut head).await.unwrap();
    drop(c);
    let t = Instant::now();
    let mut next = TcpStream::connect(srv.addr).await.unwrap();
    let got = roundtrip(&mut next, &get_req("/fast", true)).await;
    assert_eq!(status(&got), Some(200));
    assert!(t.elapsed() < Duration::from_secs(8), "{:?}", t.elapsed());
    srv.stop().await;
}

/// A server that stops does not wait for a client that does not read: the
/// system sends the rest, if the client ever takes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_does_not_read_does_not_hold_up_the_stop() {
    let srv = start_router(limits(4, 300, 5_000, 60_000), None, replies().0).await;
    let mut c = connect(srv.addr).await;
    c.write_all(&get_req(&format!("/reply/{SMALL}"), false))
        .await
        .unwrap();
    // The server has closed it by then, and still holds its place.
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    let mut other = connect(srv.addr).await;
    other
        .write_all(&get_req(&format!("/reply/{SMALL}"), false))
        .await
        .unwrap();
    let mut head = [0u8; 12];
    other.read_exact(&mut head).await.unwrap();
    let t = Instant::now();
    srv.stop().await;
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    for mut c in [c, other] {
        let (got, closed) = read_all(&mut c, Duration::from_secs(10)).await;
        assert!(closed && got.len() >= SMALL, "{} bytes", got.len());
    }
}
