//! Requests of the largest size a setting allows come through the small
//! receive buffer of a connection, plain and over TLS.

use super::*;

/// The most `max_request_bytes` can be.
const LARGEST: usize = 1 << 20;
const REQUESTS: usize = 32;

async fn length(req: Request) -> String {
    let body = axum::body::to_bytes(req.into_body(), LARGEST).await;
    body.unwrap().len().to_string()
}

/// Send the requests one after another; how long all took.
async fn send<S: AsyncRead + AsyncWrite + Unpin>(mut s: S) -> Duration {
    let mut req =
        format!("POST /length HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {LARGEST}\r\n\r\n")
            .into_bytes();
    req.resize(req.len() + LARGEST, b'x');
    let want = format!("\r\n\r\n{LARGEST}");
    let t = Instant::now();
    for _ in 0..REQUESTS {
        s.write_all(&req).await.unwrap();
        s.flush().await.unwrap();
        let mut got = Vec::new();
        while !got.ends_with(want.as_bytes()) {
            let n = s.read_buf(&mut got).await.unwrap();
            assert!(n > 0, "{}", String::from_utf8_lossy(&got));
        }
    }
    t.elapsed()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_largest_requests_come_through_at_a_good_speed() {
    let l = Limits {
        max_request_bytes: LARGEST,
        ..limits(16, 20_000, 20_000, 20_000)
    };
    let app = || Router::new().route("/length", post(length));
    let srv = start_router(l.clone(), None, app()).await;
    let plain = send(TcpStream::connect(srv.addr).await.unwrap()).await;
    srv.stop().await;

    let dir = tempfile::tempdir().unwrap();
    let p = tls_util::pki(dir.path(), &["127.0.0.1"]);
    let server = tls::server_config(&tls_cfg(&p, false)).unwrap();
    let srv = start_router(l, Some(server), app()).await;
    let s = tokio_rustls::TlsConnector::from(tls_util::client_config(&p.ca, None))
        .connect(
            ServerName::try_from("127.0.0.1").unwrap(),
            TcpStream::connect(srv.addr).await.unwrap(),
        )
        .await
        .unwrap();
    let tls = send(s).await;
    srv.stop().await;

    println!("{REQUESTS} requests of 1 MiB: plain {plain:?}, TLS {tls:?}");
    // Far more than they need. A buffer that the kernel fills and empties
    // with a pause each time would take longer.
    let most = Duration::from_secs(20);
    assert!(plain < most && tls < most, "{plain:?} {tls:?}");
}
