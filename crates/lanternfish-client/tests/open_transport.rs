//! The transport mode `lfrg open` uses: it returns redirects instead of
//! refusing them, and takes an answer only when its body provably ended
//! where its framing says. Every other command keeps refusing redirects.

mod open_support;
mod support;

use std::net::TcpListener;
use std::time::Duration;

use lanternfish_client::transport::{FramedError, HttpTransport, Reply};
use open_support::*;
use support::*;

const CAP: u64 = 32 << 20;

fn get(s: &Scripted, method: &str, cap: u64) -> Result<Reply, FramedError> {
    let t = pinned(&s.url(), &s.pin(), Duration::from_secs(5));
    t.request_framed(method, &format!("{}/search", s.url()), &[], None, cap)
}

fn answer(head: &str, body: &[u8], end: End) -> Scripted {
    let mut bytes = head.as_bytes().to_vec();
    bytes.extend_from_slice(body);
    scripted(move |_| script(bytes.clone(), end))
}

fn body(n: usize) -> Vec<u8> {
    (0..n).map(|i| b'a' + (i % 26) as u8).collect()
}

/// At the transport: every answer whose end cannot be
/// proven, or that ends early, or is too large, is refused.
#[test]
fn open_never_passes_a_partial_body() {
    let b = body(2000);
    let cases: Vec<(&str, Scripted, FramedError)> = vec![
        (
            "(a) no framing, complete, clean close",
            answer(
                "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\n\r\n",
                &b,
                End::Notify,
            ),
            FramedError::Malformed,
        ),
        (
            "(b) no framing, cut, no close_notify",
            answer(
                "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\n\r\n",
                &b[..700],
                End::NoNotify,
            ),
            FramedError::Malformed,
        ),
        (
            "(c) chunked without the last chunk, clean close",
            answer(
                "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n",
                b"10\r\n0123456789abcdef\r\n",
                End::Notify,
            ),
            FramedError::Cut,
        ),
        (
            "(d) chunked without the last chunk, no close_notify",
            answer(
                "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n",
                b"10\r\n0123456789abcdef\r\n",
                End::NoNotify,
            ),
            FramedError::Cut,
        ),
        (
            "(e) content-length 5000 with 2000 bytes, clean close",
            answer(
                "HTTP/1.1 200 OK\r\ncontent-length: 5000\r\n\r\n",
                &b,
                End::Notify,
            ),
            FramedError::Cut,
        ),
        (
            "(f) content-length 5000 with 2000 bytes, no close_notify",
            answer(
                "HTTP/1.1 200 OK\r\ncontent-length: 5000\r\n\r\n",
                &b,
                End::NoNotify,
            ),
            FramedError::Cut,
        ),
        (
            "(g) both content-length and chunked",
            answer(
                "HTTP/1.1 200 OK\r\ncontent-length: 16\r\ntransfer-encoding: chunked\r\n\r\n",
                b"10\r\n0123456789abcdef\r\n0\r\n\r\n",
                End::Notify,
            ),
            FramedError::Malformed,
        ),
        (
            "(h) two content-length headers",
            answer(
                "HTTP/1.1 200 OK\r\ncontent-length: 2000\r\ncontent-length: 2000\r\n\r\n",
                &b,
                End::Notify,
            ),
            FramedError::Malformed,
        ),
        (
            "(i) content-length 12abc",
            answer(
                "HTTP/1.1 200 OK\r\ncontent-length: 12abc\r\n\r\n",
                &b,
                End::Notify,
            ),
            FramedError::Malformed,
        ),
        (
            "(l) HTTP/1.0 with chunked, cut",
            answer(
                "HTTP/1.0 200 OK\r\ntransfer-encoding: chunked\r\n\r\n",
                b"10\r\n0123456789abcdef\r\n",
                End::NoNotify,
            ),
            FramedError::Malformed,
        ),
        (
            "another transfer coding",
            answer(
                "HTTP/1.1 200 OK\r\ntransfer-encoding: gzip, chunked\r\n\r\n",
                b"10\r\n0123456789abcdef\r\n0\r\n\r\n",
                End::Notify,
            ),
            FramedError::Malformed,
        ),
        (
            "two transfer-encoding headers",
            answer(
                "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\ntransfer-encoding: chunked\r\n\r\n",
                b"10\r\n0123456789abcdef\r\n0\r\n\r\n",
                End::Notify,
            ),
            FramedError::Malformed,
        ),
        (
            "an HTTP/1.0 answer with a content-length",
            answer(
                "HTTP/1.0 200 OK\r\ncontent-length: 2000\r\n\r\n",
                &b,
                End::Notify,
            ),
            FramedError::Malformed,
        ),
    ];
    let mut wrong = Vec::new();
    for (name, s, want) in cases {
        let got = get(&s, "GET", CAP);
        if got.as_ref().err() != Some(&want) {
            let got = got.map(|r| format!("{} with {} body bytes", r.status, r.body.len()));
            wrong.push(format!("{name}: want {want:?}, got {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));

    // (j) over the cap, in both framings.
    let s = answer(
        "HTTP/1.1 200 OK\r\ncontent-length: 2000\r\n\r\n",
        &b,
        End::Notify,
    );
    assert_eq!(
        get(&s, "GET", 1000).err(),
        Some(FramedError::Large),
        "(j) length"
    );
    let mut chunked = b"7d0\r\n".to_vec();
    chunked.extend_from_slice(&b);
    chunked.extend_from_slice(b"\r\n0\r\n\r\n");
    let s = answer(
        "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n",
        &chunked,
        End::Notify,
    );
    assert_eq!(
        get(&s, "GET", 1000).err(),
        Some(FramedError::Large),
        "(j) chunked"
    );

    // (k) answers without a body need no framing.
    for head in [
        "HTTP/1.1 204 No Content\r\n\r\n",
        "HTTP/1.1 304 Not Modified\r\netag: \"x\"\r\n\r\n",
    ] {
        let s = answer(head, b"", End::Notify);
        let r = get(&s, "GET", CAP).unwrap_or_else(|e| panic!("(k) {head}: {e:?}"));
        assert!(r.body.is_empty());
    }
    let s = answer(
        "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\n\r\n",
        b"",
        End::Notify,
    );
    let r = get(&s, "HEAD", CAP).expect("(k) HEAD");
    assert_eq!(r.status, 200);

    // Framed answers pass whole, in both framings.
    let s = answer(
        "HTTP/1.1 200 OK\r\ncontent-length: 2000\r\n\r\n",
        &b,
        End::NoNotify,
    );
    assert_eq!(get(&s, "GET", CAP).unwrap().body, b);
    let s = answer(
        "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n",
        &chunked,
        End::NoNotify,
    );
    assert_eq!(get(&s, "GET", CAP).unwrap().body, b);
    let s = answer(
        "HTTP/1.1 200 OK\r\ntransfer-encoding: Chunked\r\n\r\n",
        &chunked,
        End::Notify,
    );
    assert_eq!(get(&s, "GET", CAP).unwrap().body, b);
}

#[test]
fn open_mode_returns_redirects() {
    let s = answer(
        "HTTP/1.1 303 See Other\r\nlocation: /login?return_to=%2Fsearch\r\ncontent-length: 0\r\n\r\n",
        b"",
        End::Notify,
    );
    let r = get(&s, "GET", CAP).unwrap();
    assert_eq!(r.status, 303);
    assert_eq!(r.header("location"), Some("/login?return_to=%2Fsearch"));
    assert_eq!(*s.conns.lock().unwrap(), 1);
}

#[test]
fn open_times_out_whole() {
    let s = scripted(|_| {
        script(
            b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\n\r\nabc".to_vec(),
            End::Hang,
        )
    });
    let t = pinned(&s.url(), &s.pin(), Duration::from_secs(1));
    let got = t.request_framed("GET", &format!("{}/", s.url()), &[], None, CAP);
    assert_eq!(got.err(), Some(FramedError::Timeout));
}

#[test]
fn open_mode_names_another_certificate_and_sends_nothing() {
    let s = answer(
        "HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n",
        b"ok",
        End::Notify,
    );
    let other = loopback_cert();
    let t = pinned(&s.url(), &pin_of(&other), Duration::from_secs(5));
    match t.request_framed("GET", &format!("{}/", s.url()), &[], None, CAP) {
        Err(FramedError::Pin(text)) => assert!(text.contains("is not the pinned"), "{text}"),
        other => panic!("{other:?}"),
    }
    assert!(s.heads.lock().unwrap().is_empty());
}

#[test]
fn open_mode_says_when_nothing_listens() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    drop(l);
    let c = loopback_cert();
    let url = format!("https://127.0.0.1:{port}");
    let t = pinned(&url, &pin_of(&c), Duration::from_secs(5));
    let got = t.request_framed("GET", &format!("{url}/"), &[], None, CAP);
    assert_eq!(got.err(), Some(FramedError::Refused));
}

/// Is `req` a whole request: its head, and the body its `Content-Length`
/// (none: no body) says?
fn whole(req: &[u8]) -> bool {
    let Some(head) = req.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    let body: usize = String::from_utf8_lossy(&req[..head])
        .lines()
        .filter_map(|l| l.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .map_or(0, |(_, v)| v.trim().parse().unwrap());
    req.len() >= head + 4 + body
}

/// A plain HTTP server on 127.0.0.1 that answers every request with a 303
/// to `target`.
/// It reads each request to its end first: closing with some of it unread
/// resets the connection, and the client may then lose the answer.
fn redirector(target: &str) -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let target = target.to_string();
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        for s in l.incoming() {
            let Ok(mut s) = s else { continue };
            let (mut req, mut buf) = (Vec::new(), [0u8; 8192]);
            while !whole(&req) {
                match s.read(&mut buf) {
                    Ok(n) if n > 0 => req.extend_from_slice(&buf[..n]),
                    _ => break,
                }
            }
            let _ = write!(
                s,
                "HTTP/1.1 303 See Other\r\nlocation: {target}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            );
        }
    });
    format!("http://127.0.0.1:{port}")
}

/// Guard: outside `lfrg open`, a redirect is refused as before, and its
/// target receives nothing.
#[test]
fn redirects_still_refused_outside_open() {
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    target.set_nonblocking(true).unwrap();
    let to = format!(
        "http://127.0.0.1:{}/elsewhere",
        target.local_addr().unwrap().port()
    );
    let server = redirector(&to);

    let r = lfrg(&server, ALICE, false, &["whoami"]);
    assert_eq!(r.code, 2, "{}", r.err());
    assert!(r.err().contains("redirect"), "{}", r.err());

    let r = lfrg(&server, ALICE, false, &["needle"]);
    assert_eq!(r.code, 2, "{}", r.err());
    assert!(r.err().contains("redirect"), "{}", r.err());

    let mut sys = Mem::default();
    sys.env.insert("LANTERNFISH_SERVER".into(), server.clone());
    sys.env.insert("LANTERNFISH_TOKEN".into(), ALICE.into());
    sys.input = std::io::Cursor::new(
        br#"{"jsonrpc":"2.0","id":7,"method":"ping"}
"#
        .to_vec(),
    );
    let r = lfrg_with(&mut sys, &["mcp"]);
    assert_eq!(r.code, 0, "{}", r.err());
    assert!(r.out().contains("\"id\":7"), "{}", r.out());
    assert!(r.out().contains("redirect"), "{}", r.out());

    std::thread::sleep(Duration::from_millis(200));
    assert!(
        target.accept().is_err(),
        "the redirect target was contacted"
    );
    let _ = HttpTransport::new(None).unwrap();
}

/// Two handshakes at once on one transport each report their own reason:
/// one that meets another certificate says so, and one held back meanwhile
/// that then meets the pinned certificate refused for an extra name gives
/// its own TLS reason, not the other's.
#[test]
fn open_each_handshake_keeps_its_own_reason() {
    use std::sync::Arc;
    use std::sync::mpsc::channel;

    // The pinned certificate, refused for naming another host too.
    let key = rcgen::KeyPair::generate().unwrap();
    let mut p =
        rcgen::CertificateParams::new(vec!["127.0.0.1".into(), "other.example".into()]).unwrap();
    p.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    let c = p.self_signed(&key).unwrap();
    let pinned_cert = Cert {
        der: c.der().clone(),
        key: rustls::pki_types::PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(
            key.serialize_der(),
        )),
    };
    let other = loopback_cert();
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://127.0.0.1:{}", l.local_addr().unwrap().port());
    let (held_tx, held_rx) = channel();
    let (go_tx, go_rx) = channel::<()>();
    let (pc, oc) = (server_config(&pinned_cert), server_config(&other));
    std::thread::spawn(move || {
        let handshake = |mut s: std::net::TcpStream, cfg: Arc<rustls::ServerConfig>| {
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut conn = rustls::ServerConnection::new(cfg).unwrap();
            while conn.is_handshaking() {
                if conn.complete_io(&mut s).is_err() {
                    break;
                }
            }
        };
        let (first, _) = l.accept().unwrap();
        held_tx.send(()).unwrap();
        let (second, _) = l.accept().unwrap();
        handshake(second, oc);
        go_rx.recv().unwrap();
        handshake(first, pc);
    });
    let t = Arc::new(pinned(&url, &pin_of(&pinned_cert), Duration::from_secs(10)));
    let (t2, u2) = (t.clone(), url.clone());
    let first =
        std::thread::spawn(move || t2.request_framed("GET", &format!("{u2}/"), &[], None, CAP));
    held_rx.recv().unwrap();
    match t.request_framed("GET", &format!("{url}/"), &[], None, CAP) {
        Err(FramedError::Pin(text)) => assert!(text.contains("is not the pinned"), "{text}"),
        other => panic!("second: {other:?}"),
    }
    go_tx.send(()).unwrap();
    match first.join().unwrap() {
        Err(FramedError::Tls(text)) => {
            assert!(text.contains("also names other.example"), "{text}")
        }
        other => panic!("first: {other:?}"),
    }
}
