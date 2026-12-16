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
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TransportError::Refused(s) => write!(f, "refused: {s}"),
            TransportError::Connection(s) => write!(f, "connection: {s}"),
        }
    }
}

/// Sends one request.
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
            .timeout_global(Some(Duration::from_secs(150)))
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
            .map_err(|e| TransportError::Connection(e.to_string()))?;
        Ok(Reply {
            status,
            headers,
            body,
        })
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
