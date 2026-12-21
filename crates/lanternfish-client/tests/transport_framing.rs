//! Every command's transport takes an answer only when its framing says
//! where the body ends: `Content-Length` reached, or the final chunk.
//! A body that ends where the connection ends cannot be told apart from
//! a cut one, so it is an error even when it looks complete; so is a body
//! cut before its declared end. Shown for `lfrg <pattern>` and `lfrg mcp`.

mod support;

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::time::Duration;

use serde_json::json;
use support::*;

const UNFRAMED: &str = "does not say where it ends";
const CUT: &str = "ended before its declared end";
const MALFORMED: &str = "not well-formed HTTP";

/// Reads one whole request (head and `content-length` body) from `s`.
fn read_request(s: &mut TcpStream) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        match s.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_ascii_lowercase();
    let len: usize = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    while buf.len() < head_end + len {
        match s.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
}

/// A plain HTTP server on 127.0.0.1 that answers every request with
/// `bytes`, then closes the connection cleanly (FIN, no reset).
fn stub(bytes: Vec<u8>) -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { continue };
            let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
            read_request(&mut s);
            let _ = s.write_all(&bytes);
            let _ = s.flush();
            let _ = s.shutdown(Shutdown::Write);
            let mut sink = [0u8; 4096];
            while matches!(s.read(&mut sink), Ok(n) if n > 0) {}
        }
    });
    format!("http://127.0.0.1:{port}")
}

/// The ways an answer can be framed, for `body`.
fn framed(body: &[u8]) -> Vec<u8> {
    let mut b = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    b.extend_from_slice(body);
    b
}

fn chunked(body: &[u8], last: bool) -> Vec<u8> {
    let mut b =
        b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\n\r\n"
            .to_vec();
    b.extend_from_slice(format!("{:x}\r\n", body.len()).as_bytes());
    b.extend_from_slice(body);
    b.extend_from_slice(b"\r\n");
    if last {
        b.extend_from_slice(b"0\r\n\r\n");
    }
    b
}

fn close_delimited(body: &[u8]) -> Vec<u8> {
    let mut b = b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\r\n".to_vec();
    b.extend_from_slice(body);
    b
}

/// `Content-Length` says more than is sent before the close.
fn short(body: &[u8]) -> Vec<u8> {
    let mut b = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
        body.len() + 40
    )
    .into_bytes();
    b.extend_from_slice(body);
    b
}

/// A chunked answer whose chunk header is not a hex length.
fn bad_chunk(body: &[u8]) -> Vec<u8> {
    let mut b =
        b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\n\r\nzz\r\n"
            .to_vec();
    b.extend_from_slice(body);
    b.extend_from_slice(b"\r\n0\r\n\r\n");
    b
}

fn search_page() -> Vec<u8> {
    env(vec![row("src/found.rs")], true, None, vec![], None)
        .to_string()
        .into_bytes()
}

fn search(server: &str) -> Ran {
    lfrg(server, ALICE, false, &["needle"])
}

#[test]
fn search_takes_a_well_framed_answer() {
    for (case, bytes) in [
        ("content-length", framed(&search_page())),
        ("chunked", chunked(&search_page(), true)),
    ] {
        let r = search(&stub(bytes));
        assert_eq!(r.code, 0, "{case}: {}", r.err());
        assert!(r.out().contains("src/found.rs"), "{case}: {}", r.out());
    }
}

#[test]
fn search_refuses_an_answer_whose_end_cannot_be_told() {
    let page = search_page();
    // Complete and valid JSON: only the framing can tell it is not whole.
    let cases = [
        (
            "close-delimited, complete",
            close_delimited(&page),
            UNFRAMED,
        ),
        ("content-length, cut", short(&page[..page.len() - 1]), CUT),
        ("chunked, no last chunk", chunked(&page, false), CUT),
        ("chunked, bad chunk header", bad_chunk(&page), MALFORMED),
    ];
    let mut wrong = Vec::new();
    for (case, bytes, want) in cases {
        let r = search(&stub(bytes));
        if r.code != 2 || !r.err().contains(want) || !r.out().is_empty() {
            wrong.push(format!(
                "{case}: code {} out {:?} err {:?}",
                r.code,
                r.out(),
                r.err()
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

fn mcp(server: &str) -> Ran {
    let mut sys = Mem::default();
    sys.env.insert("LANTERNFISH_SERVER".into(), server.into());
    sys.env.insert("LANTERNFISH_TOKEN".into(), ALICE.into());
    sys.input = std::io::Cursor::new(
        br#"{"jsonrpc":"2.0","id":7,"method":"ping"}
"#
        .to_vec(),
    );
    lfrg_with(&mut sys, &["mcp"])
}

fn pong() -> Vec<u8> {
    json!({"jsonrpc": "2.0", "id": 7, "result": {"seen": "pong-from-server"}})
        .to_string()
        .into_bytes()
}

#[test]
fn mcp_takes_a_well_framed_answer() {
    for (case, bytes) in [
        ("content-length", framed(&pong())),
        ("chunked", chunked(&pong(), true)),
    ] {
        let r = mcp(&stub(bytes));
        assert_eq!(r.code, 0, "{case}: {}", r.err());
        assert!(r.out().contains("pong-from-server"), "{case}: {}", r.out());
    }
}

#[test]
fn mcp_refuses_an_answer_whose_end_cannot_be_told() {
    let p = pong();
    let cases = [
        ("close-delimited, complete", close_delimited(&p), UNFRAMED),
        ("content-length, cut", short(&p), CUT),
        ("chunked, no last chunk", chunked(&p, false), CUT),
        ("chunked, bad chunk header", bad_chunk(&p), MALFORMED),
    ];
    let mut wrong = Vec::new();
    for (case, bytes, want) in cases {
        let r = mcp(&stub(bytes));
        let out = r.out();
        // The server was reached: an internal error (-32603) for the
        // request's own id, never "cannot reach the server" (-32000).
        let v: Option<serde_json::Value> = out
            .lines()
            .next()
            .and_then(|l| serde_json::from_str(l).ok());
        let ok = v.as_ref().is_some_and(|v| {
            v["id"] == json!(7)
                && v["error"]["code"] == json!(-32603)
                && v["error"]["message"]
                    .as_str()
                    .is_some_and(|m| m.contains(want))
        });
        if r.code != 0 || out.contains("pong-from-server") || out.lines().count() != 1 || !ok {
            wrong.push(format!("{case}: code {} out {out:?}", r.code));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// HTTP/1.0 says where its body ends only with a `Content-Length`:
/// taken then, refused when cut, and chunked over HTTP/1.0 (read to the
/// close) is refused.
#[test]
fn http10_is_taken_only_with_a_content_length() {
    let as10 = |b: Vec<u8>| {
        let mut b = b;
        b[..8].copy_from_slice(b"HTTP/1.0");
        b
    };
    let page = search_page();
    let r = search(&stub(as10(framed(&page))));
    assert_eq!(r.code, 0, "{}", r.err());
    assert!(r.out().contains("src/found.rs"), "{}", r.out());

    let mut wrong = Vec::new();
    for (case, bytes, want) in [
        ("1.0 content-length, cut", as10(short(&page)), CUT),
        (
            "1.0 close-delimited",
            as10(close_delimited(&page)),
            UNFRAMED,
        ),
        (
            "1.0 chunked, complete",
            as10(chunked(&page, true)),
            UNFRAMED,
        ),
    ] {
        let r = search(&stub(bytes));
        if r.code != 2 || !r.err().contains(want) || !r.out().is_empty() {
            wrong.push(format!(
                "{case}: code {} out {:?} err {:?}",
                r.code,
                r.out(),
                r.err()
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");

    let r = mcp(&stub(as10(framed(&pong()))));
    assert!(r.out().contains("pong-from-server"), "{}", r.out());
}
