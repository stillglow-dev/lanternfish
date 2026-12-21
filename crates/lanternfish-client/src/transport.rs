//! The HTTP transport (design §2, §3): `ureq` on rustls (ring) with the
//! `webpki-roots` trust store, or only the certificates of `--ca-file`.
//! No redirects are followed and no proxy is used, so a token is only ever
//! sent to the origin it was configured for.

use std::time::Duration;

/// A reply.
#[derive(Debug, Clone)]
pub struct Reply {
    /// Status code.
    pub status: u16,
    /// Lowercase header names and values.
    pub headers: Vec<(String, String)>,
    /// Body.
    pub body: Vec<u8>,
}

impl Reply {
    /// The first value of header `name` (lowercase).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

/// A transport failure.
#[derive(Debug, Clone)]
pub enum TransportError {
    /// Refused before sending (bad URL, bad CA file, a redirect).
    Refused(String),
    /// Connection or protocol failure.
    Connection(String),
    /// An answer refused because its end cannot be told, it ended before
    /// its declared end, or it is too large.
    Answer(String),
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TransportError::Refused(s) => write!(f, "refused: {s}"),
            TransportError::Connection(s) => write!(f, "connection: {s}"),
            TransportError::Answer(s) => f.write_str(s),
        }
    }
}

/// Sends one request. A server that was reached but whose answer is not
/// taken (its end cannot be told, it was cut, or it is malformed) gives
/// [`TransportError::Answer`].
pub trait Transport: std::fmt::Debug {
    /// Send `method url` with `headers` and `body`.
    fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, String)],
        body: Option<&[u8]>,
    ) -> Result<Reply, TransportError>;
}

/// Most bytes of one response body (a search page is capped by the server
/// far below this).
const MAX_BODY: u64 = 256 << 20;

/// The real transport.
#[derive(Debug)]
pub struct HttpTransport {
    agent: ureq::Agent,
}

/// How a transport verifies servers: only the `ca_pem` certificates (else
/// `webpki-roots`), and a pin for one origin (design `lfrg-mcp.md` §3).
#[derive(Debug, Clone, Default)]
pub struct Tls {
    /// PEM certificates of the only CAs to trust.
    pub ca_pem: Option<Vec<u8>>,
    /// The certificate pin from `lfrg setup`.
    pub pin: Option<crate::pin::Pin>,
}

impl Tls {
    /// Only `ca_pem`, no pin.
    pub fn ca(ca_pem: Option<&[u8]>) -> Self {
        Tls {
            ca_pem: ca_pem.map(<[u8]>::to_vec),
            pin: None,
        }
    }
}

impl HttpTransport {
    /// A transport trusting `webpki-roots`, or only the certificates in
    /// `ca_pem` when given.
    pub fn new(ca_pem: Option<&[u8]>) -> Result<Self, TransportError> {
        Self::with_tls(&Tls::ca(ca_pem))
    }

    /// A transport for `tls`: with a pin, connections to the pinned
    /// origin accept exactly the pinned certificate; every other
    /// connection is verified as without one.
    pub fn with_tls(tls: &Tls) -> Result<Self, TransportError> {
        Self::with_tls_timeout(tls, Duration::from_secs(150))
    }

    /// [`HttpTransport::with_tls`] with `timeout` for a whole exchange
    /// (150 s there).
    pub fn with_tls_timeout(tls: &Tls, timeout: Duration) -> Result<Self, TransportError> {
        let mut cfg = ureq::Agent::config_builder();
        if let Some(pem) = &tls.ca_pem {
            let mut certs = Vec::new();
            for item in ureq::tls::parse_pem(pem) {
                match item {
                    Ok(ureq::tls::PemItem::Certificate(c)) => certs.push(c),
                    Ok(_) => {}
                    Err(e) => return Err(TransportError::Refused(format!("ca file: {e}"))),
                }
            }
            if certs.is_empty() {
                return Err(TransportError::Refused(
                    "the CA file holds no certificate".into(),
                ));
            }
            cfg = cfg.tls_config(
                ureq::tls::TlsConfig::builder()
                    .root_certs(ureq::tls::RootCerts::new_with_certs(&certs))
                    .build(),
            );
        }
        let config = cfg
            .http_status_as_error(false)
            .max_redirects(0)
            .proxy(None)
            .timeout_connect(Some(Duration::from_secs(10)))
            // Batch searches may take the server's 120 s deadline.
            .timeout_global(Some(timeout))
            .build();
        let agent = match &tls.pin {
            None => config.new_agent(),
            Some(pin) => {
                use ureq::unversioned::resolver::DefaultResolver;
                use ureq::unversioned::transport::{Connector, RustlsConnector, TcpConnector};
                let pinned = crate::pin::PinnedConnector::new(pin.clone(), tls.ca_pem.as_deref())
                    .map_err(TransportError::Refused)?;
                // ureq 3.5.2's own chain, less the proxy connectors (no
                // proxy is ever used), with the pin before ureq's rustls:
                // the pinned origin is wrapped by the pin, anything else
                // passes through to ordinary verification.
                let connector =
                    ().chain(TcpConnector::default())
                        .chain(pinned)
                        .chain(RustlsConnector::default());
                ureq::Agent::with_parts(config, connector, DefaultResolver::default())
            }
        };
        Ok(HttpTransport { agent })
    }
}

impl Transport for HttpTransport {
    fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, String)],
        body: Option<&[u8]>,
    ) -> Result<Reply, TransportError> {
        let mut b = ureq::http::Request::builder().method(method).uri(url);
        for (n, v) in headers {
            b = b.header(*n, v.as_str());
        }
        let res = match body {
            Some(body) => {
                let req = b
                    .body(body.to_vec())
                    .map_err(|e| TransportError::Refused(format!("request: {e}")))?;
                self.agent.run(req)
            }
            None => {
                let req = b
                    .body(())
                    .map_err(|e| TransportError::Refused(format!("request: {e}")))?;
                self.agent.run(req)
            }
        };
        let mut resp = match res {
            Ok(r) => r,
            Err(ureq::Error::TooManyRedirects) | Err(ureq::Error::RedirectFailed) => {
                return Err(TransportError::Refused("redirect".into()));
            }
            Err(e) => return Err(TransportError::Connection(e.to_string())),
        };
        let status = resp.status().as_u16();
        if (300..400).contains(&status) {
            return Err(TransportError::Refused(format!(
                "the server answered with a redirect ({status}); give its final URL"
            )));
        }
        // The same framing rule as `lfrg open`: a body is whole only when
        // its framing says so, never because the connection ended.
        // An HTTP/1.0 answer with a Content-Length is taken here (its end
        // can be told); `lfrg open` keeps its stricter HTTP/1.1-only rule.
        let declared = framing(
            method,
            status,
            resp.version(),
            resp.headers(),
            MAX_BODY,
            true,
        )
        .map_err(answer_error)?;
        let headers = resp
            .headers()
            .iter()
            .filter_map(|(n, v)| {
                v.to_str()
                    .ok()
                    .map(|v| (n.as_str().to_ascii_lowercase(), v.to_string()))
            })
            .collect();
        let body = resp
            .body_mut()
            .with_config()
            .limit(MAX_BODY)
            .read_to_vec()
            .map_err(|e| {
                let text = e.to_string();
                match framed_error(e, true) {
                    f @ (FramedError::Cut | FramedError::Large) => answer_error(f),
                    // The head was read, so a protocol error here (a bad
                    // chunk header) is about the server's answer.
                    FramedError::Malformed => TransportError::Answer(
                        "the server's answer is not well-formed HTTP, so it was not taken".into(),
                    ),
                    _ => TransportError::Connection(text),
                }
            })?;
        // Unreachable under the current ureq (a cut body raises EOF first); kept as a guard.
        if declared.is_some_and(|n| n != body.len() as u64) {
            return Err(answer_error(FramedError::Cut));
        }
        Ok(Reply {
            status,
            headers,
            body,
        })
    }
}

/// The [`TransportError`] for an answer the framing rule refuses.
fn answer_error(e: FramedError) -> TransportError {
    TransportError::Answer(
        match e {
            FramedError::Cut => "the server's answer ended before its declared end",
            FramedError::Large => "the server's answer is larger than 256 MiB",
            _ => {
                "the server's answer does not say where it ends (one Content-Length, \
                 or chunked encoding over HTTP/1.1, is needed), so a cut answer \
                 could not be told from a whole one"
            }
        }
        .into(),
    )
}

/// Why [`HttpTransport::request_framed`] took no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FramedError {
    /// The request could not be built.
    Request(String),
    /// The answer does not say where its body ends, or says it in a way
    /// this mode does not take.
    Malformed,
    /// The answer ended before its declared end.
    Cut,
    /// The body is larger than the cap.
    Large,
    /// No whole answer within the timeout.
    Timeout,
    /// No connection.
    Refused,
    /// The TLS handshake failed.
    Tls(String),
    /// The pinned origin presented another certificate (the refusal text).
    Pin(String),
}

impl HttpTransport {
    /// One exchange for `lfrg open`: a 3xx answer is returned, not
    /// refused, and an answer is returned only when its body provably
    /// ended where its framing says, and is at most `max_body` bytes.
    /// Everything else uses [`Transport::request`], which applies the same
    /// framing rule but also takes HTTP/1.0 with one Content-Length.
    pub fn request_framed(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, String)],
        body: Option<&[u8]>,
        max_body: u64,
    ) -> Result<Reply, FramedError> {
        let mut b = ureq::http::Request::builder().method(method).uri(url);
        for (n, v) in headers {
            b = b.header(*n, v.as_str());
        }
        let res = match body {
            Some(body) => {
                let req = b
                    .body(body.to_vec())
                    .map_err(|e| FramedError::Request(e.to_string()))?;
                self.agent.run(req)
            }
            None => {
                let req = b
                    .body(())
                    .map_err(|e| FramedError::Request(e.to_string()))?;
                self.agent.run(req)
            }
        };
        let mut resp = res.map_err(|e| framed_error(e, false))?;
        let status = resp.status().as_u16();
        let declared = framing(
            method,
            status,
            resp.version(),
            resp.headers(),
            max_body,
            false,
        )?;
        let headers = resp
            .headers()
            .iter()
            .filter_map(|(n, v)| {
                v.to_str()
                    .ok()
                    .map(|v| (n.as_str().to_ascii_lowercase(), v.to_string()))
            })
            .collect();
        let body = resp
            .body_mut()
            .with_config()
            .limit(max_body)
            .read_to_vec()
            .map_err(|e| framed_error(e, true))?;
        if declared.is_some_and(|n| n != body.len() as u64) {
            return Err(FramedError::Cut);
        }
        Ok(Reply {
            status,
            headers,
            body,
        })
    }
}

/// The framing rule, read from the raw headers before the body: unless
/// the answer has no body by definition (`HEAD`, 1xx, 204, 304), an
/// HTTP/1.1 answer carries exactly one `Content-Length` of digits only and
/// no `Transfer-Encoding`, or exactly one `Transfer-Encoding: chunked` and
/// no `Content-Length`. Anything else (a body that ends where the
/// connection ends, both headers, two lengths, another coding, an
/// HTTP/1.0 answer) is refused, even when its body looks complete: its end
/// cannot be told apart from a cut. Returns the declared length.
///
/// With `http10_length`, an HTTP/1.0 answer is also taken when it carries
/// one `Content-Length` and no `Transfer-Encoding`: its end can be told.
/// Chunked never counts in HTTP/1.0, as ureq reads such a body to the
/// close.
fn framing(
    method: &str,
    status: u16,
    version: ureq::http::Version,
    headers: &ureq::http::HeaderMap,
    max_body: u64,
    http10_length: bool,
) -> Result<Option<u64>, FramedError> {
    use ureq::http::Version;
    use ureq::http::header::{CONTENT_LENGTH, TRANSFER_ENCODING};
    let http11 = version == Version::HTTP_11;
    if !http11 && !(http10_length && version == Version::HTTP_10) {
        return Err(FramedError::Malformed);
    }
    if method.eq_ignore_ascii_case("HEAD") || status < 200 || status == 204 || status == 304 {
        return Ok(None);
    }
    let lengths: Vec<&[u8]> = headers
        .get_all(CONTENT_LENGTH)
        .iter()
        .map(|v| v.as_bytes())
        .collect();
    let codings: Vec<&[u8]> = headers
        .get_all(TRANSFER_ENCODING)
        .iter()
        .map(|v| v.as_bytes())
        .collect();
    match (lengths.as_slice(), codings.as_slice()) {
        ([n], []) => {
            if n.is_empty() || n.len() > 19 || !n.iter().all(u8::is_ascii_digit) {
                return Err(FramedError::Malformed);
            }
            let n: u64 = std::str::from_utf8(n)
                .ok()
                .and_then(|s| s.parse().ok())
                .ok_or(FramedError::Malformed)?;
            if n > max_body {
                return Err(FramedError::Large);
            }
            Ok(Some(n))
        }
        ([], [c]) if http11 && c.eq_ignore_ascii_case(b"chunked") => Ok(None),
        _ => Err(FramedError::Malformed),
    }
}

/// The [`FramedError`] for a ureq error, before the answer's head
/// (`in_body` false) or while reading its body.
fn framed_error(e: ureq::Error, in_body: bool) -> FramedError {
    use std::io::ErrorKind as K;
    match e {
        ureq::Error::BodyExceedsLimit(_) => FramedError::Large,
        ureq::Error::Timeout(_) => FramedError::Timeout,
        ureq::Error::Protocol(_) => FramedError::Malformed,
        ureq::Error::ConnectionFailed | ureq::Error::HostNotFound => FramedError::Refused,
        ureq::Error::Io(io) => {
            if let Some(p) = io
                .get_ref()
                .and_then(|i| i.downcast_ref::<crate::pin::PinRefusal>())
            {
                return if p.mismatch {
                    FramedError::Pin(p.text.clone())
                } else {
                    FramedError::Tls(p.text.clone())
                };
            }
            match io.kind() {
                K::TimedOut | K::WouldBlock => FramedError::Timeout,
                K::ConnectionRefused | K::AddrNotAvailable if !in_body => FramedError::Refused,
                K::InvalidData if !in_body => FramedError::Tls(io.to_string()),
                _ if in_body => FramedError::Cut,
                K::UnexpectedEof | K::ConnectionReset | K::ConnectionAborted | K::BrokenPipe => {
                    FramedError::Cut
                }
                _ => FramedError::Tls(io.to_string()),
            }
        }
        ureq::Error::Rustls(e) => FramedError::Tls(e.to_string()),
        ureq::Error::Tls(e) => FramedError::Tls(e.to_string()),
        _ if in_body => FramedError::Cut,
        other => FramedError::Tls(other.to_string()),
    }
}

/// Is `url` acceptable for sending a token: `https://`, or `http://` to a
/// literal loopback address only (design §3.4)?
pub fn url_allowed(url: &str) -> bool {
    if url.starts_with("https://") {
        return host_of(url).is_some();
    }
    if let Some(rest) = url.strip_prefix("http://") {
        // Audit L7: literal loopback addresses only; `localhost` is a name
        // a hosts file or resolver could send elsewhere, with the token in
        // clear.
        let host = authority_host(rest);
        return host == "[::1]"
            || host
                .parse::<std::net::Ipv4Addr>()
                .is_ok_and(|ip| ip.is_loopback());
    }
    false
}

/// Is `host` (as [`host_of`] gives it) a loopback name or address:
/// `localhost`, 127.0.0.0/8 or `[::1]`? Wider than [`url_allowed`] on
/// purpose: this one decides what to *refuse* (a server-named issuer that
/// would aim `lfrg login` at a local service, audit L4), so the name
/// `localhost` counts as loopback here, while [`url_allowed`], which
/// decides where a token may go in clear, trusts literal addresses only
/// (audit L7).
pub fn is_loopback_host(host: &str) -> bool {
    host == "localhost"
        || host == "[::1]"
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn authority_host(rest: &str) -> String {
    let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
    if auth.contains('@') {
        // userinfo is never accepted
        return String::new();
    }
    if auth.starts_with('[') {
        return auth
            .split_inclusive(']')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
    }
    auth.split(':').next().unwrap_or("").to_ascii_lowercase()
}

/// The host of an `http(s)://` URL.
pub fn host_of(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let h = authority_host(rest);
    (!h.is_empty()).then_some(h)
}

/// The origin (`scheme://authority`, lowercase) of an `http(s)://` URL.
pub fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = if let Some(r) = url.strip_prefix("https://") {
        ("https", r)
    } else {
        ("http", url.strip_prefix("http://")?)
    };
    let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
    (!auth.is_empty() && !auth.contains('@'))
        .then(|| format!("{scheme}://{}", auth.to_ascii_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_https_or_loopback_http_carries_a_token() {
        assert!(url_allowed("https://search.example.test"));
        assert!(url_allowed("https://search.example.test:8443/lf"));
        assert!(url_allowed("http://127.0.0.1:8080"));
        assert!(!url_allowed("http://localhost:1"));
        assert!(url_allowed("http://[::1]:9"));
        assert!(!url_allowed("http://search.example.test"));
        assert!(!url_allowed("http://127.0.0.1.example.test"));
        assert!(!url_allowed("http://user@127.0.0.1"));
        assert!(!url_allowed("https://user:pw@search.example.test"));
        assert!(!url_allowed("ftp://x"));
        assert!(!url_allowed("search.example.test"));
        assert_eq!(
            origin_of("https://S.example.test:8443/mcp?x").as_deref(),
            Some("https://s.example.test:8443")
        );
        assert_eq!(origin_of("https://u@s.example.test"), None);
    }
}
