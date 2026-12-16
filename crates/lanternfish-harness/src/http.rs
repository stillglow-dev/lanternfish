//! A deliberately tiny HTTP client for talking to a local `zoekt-webserver`.
//!
//! The harness has no HTTP crate in the workspace dependency set, and it only
//! ever POSTs JSON to `127.0.0.1`, so it speaks HTTP/1.0 over a
//! [`TcpStream`]: one request per connection, no keep-alive, and the server
//! closes the connection after the body, so no chunked decoding is needed.
//!
//! Bodies are read in bounded chunks ([`READ_CHUNK`]) and capped. A single
//! `read_to_end` on a socket is not safe for big bodies on macOS: once the
//! buffer passes 2 GiB, std asks `recv` for more than `INT_MAX` bytes and
//! the kernel answers `EINVAL` (os error 22). That is what broke Zoekt
//! answers of 15-38M lines. [`post_json_stream`] hands the body to a
//! streaming parser instead of buffering it.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use anyhow::{Context, bail};

/// Largest single read from the socket.
pub const READ_CHUNK: usize = 1 << 20;

/// A parsed HTTP response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    /// Status code, e.g. 200.
    pub status: u16,
    /// Raw body bytes.
    pub body: Vec<u8>,
}

/// A response whose body has not been read yet.
#[derive(Debug)]
pub struct StreamingResponse {
    /// Status code, e.g. 200.
    pub status: u16,
    /// The body, read in chunks of at most [`READ_CHUNK`] and failing with
    /// a clear error past the cap given to [`post_json_stream`].
    pub body: CappedReader<BufReader<TcpStream>>,
}

/// A reader that fails once more than `cap` bytes have been read, and that
/// never asks its inner reader for more than [`READ_CHUNK`] bytes at once.
#[derive(Debug)]
pub struct CappedReader<R> {
    inner: R,
    read: u64,
    cap: u64,
}

impl<R> CappedReader<R> {
    /// Wrap `inner`, allowing at most `cap` bytes.
    pub fn new(inner: R, cap: u64) -> Self {
        CappedReader {
            inner,
            read: 0,
            cap,
        }
    }

    /// Bytes read so far.
    pub fn bytes_read(&self) -> u64 {
        self.read
    }
}

impl<R: Read> Read for CappedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        // Allow one byte past the cap so that "exactly cap" and "over cap"
        // can be told apart.
        let left = self.cap.saturating_add(1).saturating_sub(self.read);
        let want = buf
            .len()
            .min(READ_CHUNK)
            .min(usize::try_from(left).unwrap_or(usize::MAX));
        if want == 0 {
            return Err(std::io::Error::other(format!(
                "HTTP response body exceeds the {} byte cap",
                self.cap
            )));
        }
        let n = self.inner.read(&mut buf[..want])?;
        self.read += n as u64;
        if self.read > self.cap {
            return Err(std::io::Error::other(format!(
                "HTTP response body exceeds the {} byte cap",
                self.cap
            )));
        }
        Ok(n)
    }
}

/// Read all of `r` into memory in bounded chunks.
pub fn read_body(r: &mut impl Read) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match r.read(&mut buf) {
            Ok(0) => return Ok(out),
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// POST `body` as `application/json` to `http://<addr><path>` and read the
/// status line and headers; the body is left to the caller. At most
/// `max_body` body bytes are accepted.
pub fn post_json_stream(
    addr: SocketAddr,
    path: &str,
    body: &[u8],
    timeout: Duration,
    max_body: u64,
) -> anyhow::Result<StreamingResponse> {
    let stream = send(addr, path, body, timeout)?;
    let mut r = BufReader::with_capacity(256 * 1024, stream);
    let mut head = Vec::new();
    loop {
        let start = head.len();
        let n = (&mut r)
            .take(16 * 1024)
            .read_until(b'\n', &mut head)
            .with_context(|| format!("reading response headers from {addr}{path}"))?;
        if n == 0 {
            bail!("malformed HTTP response: no end of headers");
        }
        if head.len() > 64 * 1024 {
            bail!("HTTP response headers too long");
        }
        if &head[start..] == b"\r\n" {
            break;
        }
    }
    let status = parse_head(&head)?;
    Ok(StreamingResponse {
        status,
        body: CappedReader::new(r, max_body),
    })
}

/// POST `body` as `application/json` to `http://<addr><path>`, reading at
/// most `max_body` bytes of response body.
pub fn post_json_capped(
    addr: SocketAddr,
    path: &str,
    body: &[u8],
    timeout: Duration,
    max_body: u64,
) -> anyhow::Result<Response> {
    let mut resp = post_json_stream(addr, path, body, timeout, max_body)?;
    let body =
        read_body(&mut resp.body).with_context(|| format!("reading response from {addr}{path}"))?;
    Ok(Response {
        status: resp.status,
        body,
    })
}

/// POST `body` as `application/json` to `http://<addr><path>` (small
/// responses: at most 64 MiB of body).
pub fn post_json(
    addr: SocketAddr,
    path: &str,
    body: &[u8],
    timeout: Duration,
) -> anyhow::Result<Response> {
    post_json_capped(addr, path, body, timeout, 64 << 20)
}

fn send(addr: SocketAddr, path: &str, body: &[u8], timeout: Duration) -> anyhow::Result<TcpStream> {
    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .with_context(|| format!("connecting to {addr}"))?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let head = format!(
        "POST {path} HTTP/1.0\r\nHost: {addr}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    // One write, so the server never sees a request split across segments
    // and closes (RST) while the body is still in flight.
    let mut request = head.into_bytes();
    request.extend_from_slice(body);
    stream.write_all(&request)?;
    stream.flush()?;
    Ok(stream)
}

/// Parse a complete HTTP/1.x response (status line, headers, body).
pub fn parse_response(raw: &[u8]) -> anyhow::Result<Response> {
    let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        bail!("malformed HTTP response: no end of headers");
    };
    let status = parse_head(&raw[..split + 4])?;
    Ok(Response {
        status,
        body: raw[split + 4..].to_vec(),
    })
}

/// Parse the status line and headers (through the blank line) and return
/// the status code.
fn parse_head(raw: &[u8]) -> anyhow::Result<u16> {
    let head = std::str::from_utf8(raw).context("non-UTF-8 HTTP headers")?;
    let head = head.trim_end_matches("\r\n");
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/1.") {
        bail!("unexpected HTTP status line {status_line:?}");
    }
    let status: u16 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .with_context(|| format!("bad HTTP status line {status_line:?}"))?;
    for line in lines {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("transfer-encoding")
            && value.trim().eq_ignore_ascii_case("chunked")
        {
            bail!("unexpected chunked response to an HTTP/1.0 request");
        }
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ok_response() {
        let r = parse_response(b"HTTP/1.0 200 OK\r\nContent-Type: x\r\n\r\n{\"a\":1}").unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.body, b"{\"a\":1}");
    }

    #[test]
    fn rejects_garbage_and_chunked() {
        assert!(parse_response(b"nonsense").is_err());
        assert!(parse_response(b"SPDY 200\r\n\r\n").is_err());
        assert!(parse_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n").is_err());
    }

    /// A reader that fails like macOS `recv` does when asked for more than
    /// `INT_MAX` bytes (scaled down here to 1 MiB + 1).
    struct PickyReader {
        left: usize,
    }

    impl Read for PickyReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if buf.len() > READ_CHUNK {
                return Err(std::io::Error::from_raw_os_error(22));
            }
            let n = buf.len().min(self.left);
            buf[..n].fill(b'x');
            self.left -= n;
            Ok(n)
        }
    }

    #[test]
    fn reads_are_chunked_and_capped() {
        let total = 5 * READ_CHUNK + 17;
        // read_to_end grows its requests past the limit and fails.
        let mut v = Vec::with_capacity(4 * READ_CHUNK);
        assert!(PickyReader { left: total }.read_to_end(&mut v).is_err());
        // The capped reader never asks for more than READ_CHUNK.
        let mut r = CappedReader::new(PickyReader { left: total }, u64::MAX);
        let mut big = vec![0u8; 4 * READ_CHUNK];
        let mut got = 0;
        loop {
            let n = r.read(&mut big).unwrap();
            if n == 0 {
                break;
            }
            got += n;
        }
        assert_eq!(got, total);
        assert_eq!(
            read_body(&mut CappedReader::new(
                PickyReader { left: total },
                total as u64
            ))
            .unwrap()
            .len(),
            total
        );
        let err = read_body(&mut CappedReader::new(
            PickyReader { left: total },
            total as u64 - 1,
        ))
        .unwrap_err();
        assert!(err.to_string().contains("byte cap"), "{err}");
    }

    #[test]
    fn round_trip_against_local_listener() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            // Read the whole request (headers plus the 2-byte body) before
            // replying; closing with unread input makes the kernel send RST.
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = s.read(&mut buf).unwrap();
                raw.extend_from_slice(&buf[..n]);
                let done = raw
                    .windows(4)
                    .position(|w| w == b"\r\n\r\n")
                    .is_some_and(|i| raw.len() >= i + 4 + 2);
                if n == 0 || done {
                    break;
                }
            }
            let req = String::from_utf8_lossy(&raw).to_string();
            s.write_all(b"HTTP/1.0 201 Created\r\n\r\nhello").unwrap();
            req
        });
        let r = post_json(addr, "/api/x", b"{}", Duration::from_secs(5)).unwrap();
        assert_eq!(r.status, 201);
        assert_eq!(r.body, b"hello");
        let req = server.join().unwrap();
        assert!(req.starts_with("POST /api/x HTTP/1.0\r\n"));
        assert!(req.contains("Content-Length: 2"));
    }
}
