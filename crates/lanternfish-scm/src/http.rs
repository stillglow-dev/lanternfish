//! The HTTP seam for REST adapters (design §2.3, M2).
//!
//! Adapters talk to a code host only through [`Transport`], so tests can
//! replay recorded responses ([`ReplayTransport`]) without any network and
//! a daemon can swap in an async client later without touching adapters.
//!
//! Rules every transport keeps (S7, design §8, §12):
//! - no redirects are followed: a 3xx is a protocol error, so a response can
//!   never carry the `Authorization` header to another origin;
//! - no proxy is taken from the environment;
//! - the response body is read up to a hard cap and a longer body is an
//!   error, never a silently shorter one;
//! - secrets travel only in headers, never in the URL.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Mutex;
use std::time::Duration;

use crate::host::BoxFut;

/// HTTP methods the adapters use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Method {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        }
    }
}

/// A header value that must not be printed (`Authorization`, `Sudo`).
#[derive(Clone, PartialEq, Eq)]
pub struct HeaderValue {
    value: String,
    sensitive: bool,
}

impl HeaderValue {
    pub fn plain(v: impl Into<String>) -> Self {
        Self {
            value: v.into(),
            sensitive: false,
        }
    }
    pub fn sensitive(v: impl Into<String>) -> Self {
        Self {
            value: v.into(),
            sensitive: true,
        }
    }
    pub fn expose(&self) -> &str {
        &self.value
    }
}

impl fmt::Debug for HeaderValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.sensitive {
            f.write_str("<redacted>")
        } else {
            write!(f, "{:?}", self.value)
        }
    }
}

/// One request. `path_and_query` starts with `/` and is appended to the
/// transport's base origin; adapters build it from validated segments.
/// `Debug` prints the body's length only: request bodies may carry hook
/// secrets (GitLab `signing_token`, Bitbucket Cloud `secret`).
#[derive(Clone, PartialEq, Eq)]
pub struct Request {
    pub method: Method,
    pub path_and_query: String,
    pub headers: Vec<(String, HeaderValue)>,
    pub body: Option<Vec<u8>>,
}

impl fmt::Debug for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Request")
            .field("method", &self.method)
            .field("path_and_query", &self.path_and_query)
            .field("headers", &self.headers)
            .field(
                "body",
                &self.body.as_ref().map(|b| format!("<{} bytes>", b.len())),
            )
            .finish()
    }
}

impl Request {
    pub fn get(path_and_query: impl Into<String>) -> Self {
        Self {
            method: Method::Get,
            path_and_query: path_and_query.into(),
            headers: Vec::new(),
            body: None,
        }
    }
    pub fn header(&self, name: &str) -> Option<&HeaderValue> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v)
    }
}

/// A response with a fully read, size-capped body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    /// Lower-cased names.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Failures below HTTP (no status was received, or the body broke a cap).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransportError {
    /// Connect, TLS, timeout or reset. Maps to `Transient`.
    #[error("connection: {0}")]
    Connection(String),
    /// The body exceeded the cap. Maps to `Protocol`.
    #[error("response body over {0} bytes")]
    TooLarge(u64),
    /// A redirect or another response we refuse to follow. Maps to `Protocol`.
    #[error("refused: {0}")]
    Refused(String),
}

/// The seam. Implementations must keep the module-level rules.
pub trait Transport: Send + Sync + fmt::Debug {
    /// The origin requests go to (`scheme://host[:port]`, no path).
    fn origin(&self) -> &str;
    fn send<'a>(&'a self, req: Request) -> BoxFut<'a, Result<Response, TransportError>>;
}

/// `scheme://host[:port]` of an http(s) URL with no userinfo, or `None`.
pub fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    if scheme != "https" && scheme != "http" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let ok = authority
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'));
    ok.then(|| format!("{scheme}://{}", authority.to_ascii_lowercase()))
}

/// The bare origin accepted by HTTP transports, allowing a trailing slash.
pub fn transport_origin(base: &str) -> Option<String> {
    let origin = origin_of(base)?;
    (base.trim_end_matches('/') == origin).then_some(origin)
}

/// The scheme, host and effective port that pin a Gerrit server identity.
#[derive(Debug, PartialEq, Eq)]
pub struct GerritOrigin {
    tls: bool,
    host: String,
    port: u16,
}

/// Normalize a bare Gerrit origin without changing its transport URL.
pub fn gerrit_origin(s: &str) -> Option<GerritOrigin> {
    let origin = transport_origin(s)?;
    let (scheme, authority) = origin.split_once("://")?;
    let (host, port) = if let Some(literal) = authority.strip_prefix('[') {
        let (address, suffix) = literal.split_once(']')?;
        let address = address.parse::<std::net::Ipv6Addr>().ok()?;
        let port = if suffix.is_empty() {
            None
        } else {
            Some(suffix.strip_prefix(':')?)
        };
        (address.to_string(), port)
    } else {
        let (name, port) = authority
            .split_once(':')
            .map_or((authority, None), |(h, p)| (h, Some(p)));
        if name.is_empty() || name.contains(['[', ']']) {
            return None;
        }
        (name.to_owned(), port)
    };
    let tls = scheme == "https";
    let port = match port {
        Some(p) => p.parse::<u16>().ok()?,
        None if tls => 443,
        None => 80,
    };
    Some(GerritOrigin { tls, host, port })
}

/// Both endpoints must be valid bare origins with the same server identity.
pub fn same_transport_origin(left: &str, right: &str) -> bool {
    gerrit_origin(left).is_some_and(|a| Some(a) == gerrit_origin(right))
}

/// A blocking transport over `ureq`. Its futures do the whole request on
/// first poll, so call it from a blocking context (a worker thread or
/// `spawn_blocking`); an async client replaces it when the daemon lands.
#[derive(Debug)]
pub struct UreqTransport {
    origin: String,
    agent: ureq::Agent,
    max_body: u64,
}

impl UreqTransport {
    /// `base` is the host's origin; a path or userinfo is rejected.
    pub fn new(base: &str, timeout: Duration, max_body: u64) -> Result<Self, TransportError> {
        Self::build(base, timeout, max_body, None)
    }

    /// Like [`UreqTransport::new`], trusting only the certificates of
    /// `ca_pem` (a host's `ca_file`, e2e.md §6.1): the default roots are
    /// not used. The origin must be https and the PEM must hold at least
    /// one certificate.
    pub fn with_ca(
        base: &str,
        timeout: Duration,
        max_body: u64,
        ca_pem: &[u8],
    ) -> Result<Self, TransportError> {
        let mut certs = Vec::new();
        for item in ureq::tls::parse_pem(ca_pem) {
            match item {
                Ok(ureq::tls::PemItem::Certificate(c)) => certs.push(c),
                Ok(_) => {}
                Err(e) => return Err(TransportError::Refused(format!("ca_file: {e}"))),
            }
        }
        if certs.is_empty() {
            return Err(TransportError::Refused(
                "ca_file holds no certificate".into(),
            ));
        }
        Self::build(base, timeout, max_body, Some(certs))
    }

    fn build(
        base: &str,
        timeout: Duration,
        max_body: u64,
        roots: Option<Vec<ureq::tls::Certificate<'static>>>,
    ) -> Result<Self, TransportError> {
        let origin = transport_origin(base).ok_or_else(|| {
            TransportError::Refused("base URL must be an origin without a path".into())
        })?;
        let mut cfg = ureq::Agent::config_builder();
        if let Some(roots) = roots {
            if !origin.starts_with("https://") {
                return Err(TransportError::Refused(
                    "a ca_file needs an https origin".into(),
                ));
            }
            cfg = cfg.tls_config(
                ureq::tls::TlsConfig::builder()
                    .root_certs(ureq::tls::RootCerts::new_with_certs(&roots))
                    .build(),
            );
        }
        let agent = cfg
            .http_status_as_error(false)
            .max_redirects(0)
            .proxy(None)
            .timeout_global(Some(timeout))
            .https_only(origin.starts_with("https://"))
            .build()
            .new_agent();
        Ok(Self {
            origin,
            agent,
            max_body,
        })
    }

    fn send_blocking(&self, req: Request) -> Result<Response, TransportError> {
        if !req.path_and_query.starts_with('/') || req.path_and_query.starts_with("//") {
            return Err(TransportError::Refused(
                "path must be origin-relative".into(),
            ));
        }
        let url = format!("{}{}", self.origin, req.path_and_query);
        let mut b = ureq::http::Request::builder()
            .method(req.method.as_str())
            .uri(url);
        for (n, v) in &req.headers {
            b = b.header(n.as_str(), v.expose());
        }
        let has_body = req.body.is_some();
        let built = b
            .body(req.body.unwrap_or_default())
            .map_err(|e| TransportError::Refused(format!("build request: {e}")))?;
        let res = if has_body {
            self.agent.run(built)
        } else {
            let (parts, _) = built.into_parts();
            self.agent.run(ureq::http::Request::from_parts(parts, ()))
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
            return Err(TransportError::Refused(format!("redirect status {status}")));
        }
        let headers = resp
            .headers()
            .iter()
            .filter_map(|(n, v)| {
                v.to_str()
                    .ok()
                    .map(|v| (n.as_str().to_ascii_lowercase(), v.to_string()))
            })
            .collect();
        let body = match resp
            .body_mut()
            .with_config()
            .limit(self.max_body)
            .read_to_vec()
        {
            Ok(b) => b,
            Err(ureq::Error::BodyExceedsLimit(n)) => return Err(TransportError::TooLarge(n)),
            Err(e) => return Err(TransportError::Connection(e.to_string())),
        };
        Ok(Response {
            status,
            headers,
            body,
        })
    }
}

impl Transport for UreqTransport {
    fn origin(&self) -> &str {
        &self.origin
    }
    fn send<'a>(&'a self, req: Request) -> BoxFut<'a, Result<Response, TransportError>> {
        Box::pin(async move { self.send_blocking(req) })
    }
}

/// The key a replayed exchange is matched on: method, path and query, and
/// the principal: the `Sudo` header (the impersonated account), the Gerrit
/// `X-Gerrit-RunAs` header (keyed as `runas:<account>`), or the
/// label registered for the request's `Authorization` value (a delegated
/// user token, [`ReplayTransport::label_auth`]). A fixture can therefore
/// never answer a user-scoped request with a sync-identity response.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReplayKey {
    pub method: Method,
    pub path_and_query: String,
    pub sudo: Option<String>,
}

/// A strict replay transport for recorded-response tests: an unknown
/// request is answered with status 599 and recorded in [`Self::misses`], so
/// a test that expects success fails loudly instead of seeing a default.
#[derive(Debug, Default)]
pub struct ReplayTransport {
    origin: String,
    exchanges: BTreeMap<ReplayKey, Response>,
    log: Mutex<Vec<Request>>,
    misses: Mutex<Vec<ReplayKey>>,
    auth_labels: BTreeMap<String, String>,
}

impl ReplayTransport {
    pub fn new(origin: &str) -> Self {
        Self {
            origin: origin.to_string(),
            ..Self::default()
        }
    }
    pub fn add(&mut self, key: ReplayKey, resp: Response) {
        self.exchanges.insert(key, resp);
    }
    /// Requests whose `Authorization` header is exactly `authorization`
    /// (and that carry no `Sudo`) are matched with `sudo = Some(label)`.
    pub fn label_auth(&mut self, authorization: &str, label: &str) {
        self.auth_labels
            .insert(authorization.to_string(), label.to_string());
    }
    /// Every request sent so far, in order.
    pub fn log(&self) -> Vec<Request> {
        self.log.lock().expect("replay log").clone()
    }
    /// Requests that matched no exchange.
    pub fn misses(&self) -> Vec<ReplayKey> {
        self.misses.lock().expect("replay misses").clone()
    }
}

impl Transport for ReplayTransport {
    fn origin(&self) -> &str {
        &self.origin
    }
    fn send<'a>(&'a self, req: Request) -> BoxFut<'a, Result<Response, TransportError>> {
        let key = ReplayKey {
            method: req.method,
            path_and_query: req.path_and_query.clone(),
            sudo: req
                .header("Sudo")
                .map(|v| v.expose().to_string())
                .or_else(|| {
                    req.header("X-Gerrit-RunAs")
                        .map(|v| format!("runas:{}", v.expose()))
                })
                .or_else(|| {
                    req.header("Authorization")
                        .and_then(|v| self.auth_labels.get(v.expose()).cloned())
                }),
        };
        self.log.lock().expect("replay log").push(req);
        let out = match self.exchanges.get(&key) {
            Some(r) => Ok(r.clone()),
            None => {
                self.misses.lock().expect("replay misses").push(key);
                Ok(Response {
                    status: 599,
                    headers: vec![],
                    body: b"no recorded exchange".to_vec(),
                })
            }
        };
        Box::pin(std::future::ready(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_parsing_rejects_userinfo_and_odd_schemes() {
        assert_eq!(
            origin_of("https://Git.Example.test:3000/a/b").as_deref(),
            Some("https://git.example.test:3000")
        );
        assert_eq!(
            origin_of("http://127.0.0.1:3000").as_deref(),
            Some("http://127.0.0.1:3000")
        );
        assert!(origin_of("https://u:p@git.example.test").is_none());
        assert!(origin_of("file:///etc/passwd").is_none());
        assert!(origin_of("ssh://git.example.test").is_none());
        assert!(origin_of("https://").is_none());
        assert!(origin_of("https://a b").is_none());
    }

    #[test]
    fn gerrit_origin_pins_compare_ports_and_ipv6_numerically() {
        for (left, right) in [
            ("http://g.test:080/", "http://g.test"),
            ("https://g.test:00443", "https://g.test/"),
            ("https://g.test:08443", "https://g.test:8443"),
            (
                "https://[2001:0db8:0:0:0:0:0:1]:00443/",
                "https://[2001:db8::1]",
            ),
        ] {
            assert!(same_transport_origin(left, right), "{left} {right}");
            assert_eq!(
                UreqTransport::new(left, Duration::from_secs(1), 1)
                    .unwrap()
                    .origin(),
                left.trim_end_matches('/')
            );
        }
        for different in [
            "http://[::1]",
            "https://[::2]",
            "https://[::1]:444",
            "https://[::1]/api",
            "https://user@[::1]",
            "https://[::1]:65536",
            "https://[::1]:",
            "https://[::1]suffix",
        ] {
            assert!(
                !same_transport_origin("https://[::1]", different),
                "{different}"
            );
        }
    }

    #[test]
    fn ureq_transport_needs_a_bare_origin() {
        let t = Duration::from_secs(1);
        assert!(UreqTransport::new("https://git.example.test", t, 1).is_ok());
        assert!(UreqTransport::new("https://git.example.test/", t, 1).is_ok());
        assert!(UreqTransport::new("https://git.example.test/api", t, 1).is_err());
        assert!(UreqTransport::new("https://tok@git.example.test", t, 1).is_err());
    }

    /// A `ca_file` must hold a certificate and needs an https origin; a
    /// valid one builds (the live e2e stand checks the chain itself).
    #[test]
    fn ca_file_transport_checks_its_inputs() {
        let t = Duration::from_secs(1);
        let no_cert = b"-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n";
        assert!(UreqTransport::with_ca("https://127.0.0.1:1", t, 1, b"").is_err());
        assert!(UreqTransport::with_ca("https://127.0.0.1:1", t, 1, no_cert).is_err());
        // A self-signed CA certificate (P-256; its key was discarded).
        let ca = b"-----BEGIN CERTIFICATE-----
MIIBkTCCATegAwIBAgIUVo745vvgjyPq0rXMo2qxp2owML0wCgYIKoZIzj0EAwIw
HjEcMBoGA1UEAwwTbGFudGVybmZpc2ggdGVzdCBDQTAeFw0yNjEyMDExODQ3MjBa
Fw0zNjExMjgxODQ3MjBaMB4xHDAaBgNVBAMME2xhbnRlcm5maXNoIHRlc3QgQ0Ew
WTATBgcqhkjOPQIBBggqhkjOPQMBBwNCAASwwlx4oDjA6wOzvYc86f/zOIKQiXTz
IGKr4BPVPmMsKlGgy907DcGEwYFeqWRy83HaHhzuWzzx58H74x9NjEyLo1MwUTAd
BgNVHQ4EFgQUuSaCGkvozBe2ypX7pkwV5n8cv0owHwYDVR0jBBgwFoAUuSaCGkvo
zBe2ypX7pkwV5n8cv0owDwYDVR0TAQH/BAUwAwEB/zAKBggqhkjOPQQDAgNIADBF
AiAJo90dXyi1Atj7ipCBPqkiQ82ceqL5dg3eidtrPi5ieQIhAKt7sadiNaCW94O4
zfBRNTReqTyC2fR6eyh859kK/H/H
-----END CERTIFICATE-----
";
        assert!(UreqTransport::with_ca("http://127.0.0.1:1", t, 1, ca).is_err());
        assert!(UreqTransport::with_ca("https://127.0.0.1:1", t, 1, ca).is_ok());
    }

    #[test]
    fn sensitive_headers_are_redacted_in_debug() {
        let mut r = Request::get("/x");
        r.headers.push((
            "Authorization".into(),
            HeaderValue::sensitive("token s3cr3t"),
        ));
        assert!(!format!("{r:?}").contains("s3cr3t"));
    }

    /// A localhost server that answers with a redirect to another origin:
    /// the transport must refuse it rather than follow it (no token leak).
    #[test]
    fn ureq_transport_refuses_redirects_and_caps_bodies() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let replies = [
                "HTTP/1.1 302 Found\r\nLocation: http://evil.example.test/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                format!("HTTP/1.1 200 OK\r\nContent-Length: 64\r\nConnection: close\r\n\r\n{}", "x".repeat(64)),
                "HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\nX-Total-Count: 7\r\nConnection: close\r\n\r\n{}".to_string(),
            ];
            for reply in replies {
                let (mut s, _) = l.accept().unwrap();
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                s.write_all(reply.as_bytes()).unwrap();
            }
        });
        let t = UreqTransport::new(
            &format!("http://127.0.0.1:{port}"),
            Duration::from_secs(5),
            16,
        )
        .unwrap();
        let block = |r| crate::host::testing::now_or_never(t.send(r));
        assert!(matches!(
            block(Request::get("/a")),
            Err(TransportError::Refused(_))
        ));
        assert!(matches!(
            block(Request::get("/b")),
            Err(TransportError::TooLarge(_))
        ));
        let r = block(Request::get("/c")).unwrap();
        assert_eq!((r.status, r.header("X-Total-Count")), (404, Some("7")));
        server.join().unwrap();
        assert!(matches!(
            block(Request::get("//evil.example.test/")),
            Err(TransportError::Refused(_))
        ));
    }
}
