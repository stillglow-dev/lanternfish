//! The certificate pin (design `docs/design/lfrg-mcp.md` §3, R124 R-H1).
//!
//! lfrg never installs a certificate as a trust anchor. A pin names the
//! SHA-256 of exactly one leaf certificate, for exactly one `host:port`:
//! connections to that origin accept that certificate and nothing else;
//! connections anywhere else are verified as if there were no pin
//! (`webpki-roots`, or only the `ca_file` certificates). The certificate's
//! own rules are checked with `rustls-webpki`, never a parser of ours.

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv6Addr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, RootCertStore, StreamOwned};
use sha2::{Digest, Sha256};
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, Either, LazyBuffers, NextTimeout,
    Transport as UTransport, TransportAdapter,
};

/// A pin: one certificate, for one origin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pin {
    /// The host as in a URL: lowercase, an IPv6 address bracketed and in
    /// canonical form.
    pub host: String,
    /// The port.
    pub port: u16,
    /// SHA-256 of the leaf certificate's DER bytes.
    pub sha256: [u8; 32],
    /// Was the chain verified at setup (a team or public CA's leaf)?
    pub chain: bool,
}

impl Pin {
    /// `sha256/<hex>`.
    pub fn fingerprint(&self) -> String {
        fingerprint(&self.sha256)
    }

    /// The host without IPv6 brackets (a TLS server name).
    pub fn bare_host(&self) -> &str {
        bare(&self.host)
    }

    /// The pin for `server` (`https://host[:port][/…]`) with `fp`.
    pub fn for_server(server: &str, fp: &str, chain: bool) -> Result<Pin, String> {
        let sha256 =
            parse_fingerprint(fp).ok_or("the pin is not sha256/ followed by 64 hex digits")?;
        let (host, port) = https_origin(server).ok_or("a pin needs an https:// server")?;
        Ok(Pin {
            host,
            port,
            sha256,
            chain,
        })
    }
}

/// `sha256/<lowercase hex>`.
pub fn fingerprint(h: &[u8; 32]) -> String {
    format!("sha256/{}", hex(h))
}

/// Lowercase hex.
pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// `AB:12:…`, as browsers show a fingerprint.
pub fn colon_hex(b: &[u8]) -> String {
    b.iter()
        .map(|x| format!("{x:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// `sha256/` and exactly 64 hex digits (either case).
pub fn parse_fingerprint(s: &str) -> Option<[u8; 32]> {
    let h = s.strip_prefix("sha256/")?;
    if h.len() != 64 || !h.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&h[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

/// SHA-256 of `der`.
pub fn sha256(der: &[u8]) -> [u8; 32] {
    Sha256::digest(der).into()
}

/// `localhost` or a loopback address (`127.0.0.0/8`, `::1`), unbracketed.
fn is_loopback_host(bare_host: &str) -> bool {
    bare_host.eq_ignore_ascii_case("localhost")
        || bare_host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn bare(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
}

/// A URL host normalised: lowercase; an IPv6 address bracketed and
/// canonical (so `[0:0::1]` and `[::1]` are one origin).
pub fn norm_host(h: &str) -> Option<String> {
    if let Some(inner) = h.strip_prefix('[').and_then(|x| x.strip_suffix(']')) {
        return inner.parse::<Ipv6Addr>().ok().map(|ip| format!("[{ip}]"));
    }
    (!h.is_empty()).then(|| h.to_ascii_lowercase())
}

/// `(host, port)` of an `https://` URL; the port defaults to 443.
pub fn https_origin(url: &str) -> Option<(String, u16)> {
    let rest = url.strip_prefix("https://")?;
    let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
    if auth.contains('@') {
        return None;
    }
    let (h, p) = if auth.starts_with('[') {
        let end = auth.find(']')?;
        let (h, tail) = auth.split_at(end + 1);
        match tail.strip_prefix(':') {
            Some(p) => (h, Some(p)),
            None if tail.is_empty() => (h, None),
            None => return None,
        }
    } else {
        match auth.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (auth, None),
        }
    };
    let port = match p {
        Some(p) => p.parse::<u16>().ok().filter(|p| *p != 0)?,
        None => 443,
    };
    Some((norm_host(h)?, port))
}

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// lfrg's trust without a pin: only the `ca_pem` certificates when
/// given, else `webpki-roots`.
pub fn roots(ca_pem: Option<&[u8]>) -> Result<RootCertStore, String> {
    match ca_pem {
        None => Ok(RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        }),
        Some(pem) => {
            let mut store = RootCertStore::empty();
            for item in ureq::tls::parse_pem(pem) {
                match item {
                    Ok(ureq::tls::PemItem::Certificate(c)) => store
                        .add(CertificateDer::from(c.der().to_vec()))
                        .map_err(|e| format!("ca file: {e}"))?,
                    Ok(_) => {}
                    Err(e) => return Err(format!("ca file: {e}")),
                }
            }
            if store.is_empty() {
                return Err("the CA file holds no certificate".into());
            }
            Ok(store)
        }
    }
}

fn chain_verifier(ca_pem: Option<&[u8]>) -> Result<Arc<WebPkiServerVerifier>, String> {
    WebPkiServerVerifier::builder_with_provider(Arc::new(roots(ca_pem)?), provider())
        .build()
        .map_err(|e| format!("trust store: {e}"))
}

fn server_name(bare_host: &str) -> Result<ServerName<'static>, String> {
    ServerName::try_from(bare_host.to_string())
        .map_err(|_| format!("not a TLS server name: {bare_host}"))
}

/// The rules for a self-signed pinned leaf (no chain): a parsable
/// end-entity certificate, valid now, not a CA, usable for server
/// authentication, valid for `bare_host`, and naming no DNS name but
/// `bare_host` and `localhost`.
///
/// webpki checks an end entity's own properties (validity,
/// basicConstraints, EKU) before it looks for an issuer, so with no trust
/// anchor at all `UnknownIssuer` means they all passed. webpki cannot list
/// IP-address SANs: an extra one is not refused (an accepted residual, the
/// design decision 2026-12-11: the pin is one certificate for one origin, never an
/// anchor).
pub fn check_self_signed(leaf: &[u8], bare_host: &str, now: UnixTime) -> Result<(), String> {
    let der = CertificateDer::from(leaf);
    let ee = webpki::EndEntityCert::try_from(&der)
        .map_err(|e| format!("the certificate does not parse ({e})"))?;
    let algs = provider().signature_verification_algorithms.all;
    match ee.verify_for_usage(
        algs,
        &[],
        &[],
        now,
        webpki::KeyUsage::server_auth(),
        None,
        None,
    ) {
        Err(webpki::Error::UnknownIssuer) => {}
        Err(webpki::Error::CaUsedAsEndEntity) => {
            return Err(
                "the certificate is a CA (basicConstraints CA:TRUE); lfrg pins only a leaf certificate, never a CA. Ask your operator to re-create it with CA:FALSE"
                    .into(),
            );
        }
        Err(webpki::Error::CertExpired { .. }) => return Err("the certificate has expired".into()),
        Err(webpki::Error::CertNotValidYet { .. }) => {
            return Err("the certificate is not valid yet".into());
        }
        Err(e) => return Err(format!("the certificate is refused ({e})")),
        Ok(_) => {
            return Err("the certificate is refused (it verified with no trust anchor)".into());
        }
    }
    let name = server_name(bare_host)?;
    ee.verify_is_valid_for_subject_name(&name)
        .map_err(|_| format!("the certificate is not issued for {bare_host}"))?;
    for n in ee.valid_dns_names() {
        let n = n.to_ascii_lowercase();
        if n != bare_host && n != "localhost" {
            return Err(format!(
                "the certificate also names {n}; a self-signed pin may name only {bare_host} and loopback names (if your team's CA issued it, pass --ca-file with that CA)"
            ));
        }
    }
    Ok(())
}

/// What a server presented in a handshake.
#[derive(Debug, Clone)]
pub struct Presented {
    /// The leaf, DER.
    pub leaf: Vec<u8>,
    /// The rest of the chain, DER.
    pub intermediates: Vec<Vec<u8>>,
}

/// Decide a pin's mode for `presented` (setup, design §3.3): the pin must
/// match; then chain mode if the chain verifies for `bare_host` against
/// lfrg's trust (`ca_pem`, else `webpki-roots`), else the self-signed
/// rules. Returns `chain`.
pub fn classify(
    presented: &Presented,
    bare_host: &str,
    pin: &[u8; 32],
    ca_pem: Option<&[u8]>,
) -> Result<bool, String> {
    let got = sha256(&presented.leaf);
    if !ct_eq(&got, pin) {
        return Err(format!(
            "the server presents {}; the bundle pins {}",
            fingerprint(&got),
            fingerprint(pin)
        ));
    }
    let now = UnixTime::now();
    let leaf = CertificateDer::from(presented.leaf.clone());
    let inter: Vec<CertificateDer<'static>> = presented
        .intermediates
        .iter()
        .map(|c| CertificateDer::from(c.clone()))
        .collect();
    let name = server_name(bare_host)?;
    if chain_verifier(ca_pem)?
        .verify_server_cert(&leaf, &inter, &name, &[], now)
        .is_ok()
    {
        return Ok(true);
    }
    check_self_signed(&presented.leaf, bare_host, now)?;
    Ok(false)
}

fn ct_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// ------------------------------------------------------------- verifier

/// Accepts exactly the pinned certificate, for the pinned host only, and
/// still checks the handshake signature with its key.
#[derive(Debug)]
struct PinVerifier {
    pin: Pin,
    chain: Option<Arc<WebPkiServerVerifier>>,
    provider: Arc<CryptoProvider>,
    why: Arc<Mutex<Option<String>>>,
    /// Set when the refusal was another certificate than the pinned one.
    mismatch: Arc<AtomicBool>,
}

impl PinVerifier {
    fn refuse(&self, m: String) -> Result<ServerCertVerified, rustls::Error> {
        *self.why.lock().expect("why lock") = Some(m.clone());
        Err(rustls::Error::General(m))
    }
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        // Only the connector's pinned origin comes here; checked again.
        let name = match server_name {
            ServerName::IpAddress(ip) => IpAddr::from(*ip).to_string(),
            other => other.to_str().to_ascii_lowercase(),
        };
        if name != self.pin.bare_host() {
            return self.refuse(format!("the pin is for {}, not {name}", self.pin.host));
        }
        let got = sha256(end_entity.as_ref());
        if !ct_eq(&got, &self.pin.sha256) {
            self.mismatch.store(true, Ordering::SeqCst);
            if is_loopback_host(self.pin.bare_host()) {
                // A loopback origin is most often a lanternfish quick start
                // (or a member's SSH tunnel): name its cases too.
                return self.refuse(format!(
                    "https://{}:{}: the server there is not the one lfrg was set up for (its certificate {} is not the pinned {}); nothing was sent. If this is a lanternfish quick start: start it (lanternfish-quickstart start); if it is running, another program holds this port. If the server's certificate was renewed: run `lfrg setup --repin <new pin>`, or, for a quick start, `lanternfish-quickstart start` rewrites lfrg's files; then restart your agent, which keeps the certificate it started with.",
                    self.pin.host,
                    self.pin.port,
                    fingerprint(&got),
                    self.pin.fingerprint()
                ));
            }
            return self.refuse(format!(
                "the server's certificate ({}) is not the one pinned by lfrg setup ({}); if your operator renewed it, run `lfrg setup --repin <new pin>`, then restart your agent (a running lfrg mcp keeps the pin it started with)",
                fingerprint(&got),
                self.pin.fingerprint()
            ));
        }
        match &self.chain {
            Some(v) => {
                if let Err(e) =
                    v.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
                {
                    return self.refuse(format!("the pinned certificate's chain: {e}"));
                }
            }
            None => {
                if let Err(e) = check_self_signed(end_entity.as_ref(), self.pin.bare_host(), now) {
                    return self.refuse(e);
                }
            }
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

// ------------------------------------------------------------- connector

/// A ureq connector that wraps TLS with the pin for the pinned origin
/// only; every other connection passes through to ureq's own rustls
/// connector (ordinary verification).
#[derive(Debug)]
pub struct PinnedConnector {
    pin: Pin,
    config: Arc<ClientConfig>,
    why: Arc<Mutex<Option<String>>>,
    mismatch: Arc<AtomicBool>,
}

/// Why the pinned origin's handshake was refused: the text shown to the
/// user, and whether the server presented another certificate than the
/// pinned one (rather than, say, an expired pinned certificate).
#[derive(Debug, Clone)]
pub struct PinRefusal {
    /// The refusal, as shown.
    pub text: String,
    /// Another certificate than the pinned one was presented.
    pub mismatch: bool,
}

impl std::fmt::Display for PinRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for PinRefusal {}

impl PinnedConnector {
    /// A connector for `pin`; chain mode verifies against `ca_pem` (else
    /// `webpki-roots`) as well.
    pub fn new(pin: Pin, ca_pem: Option<&[u8]>) -> Result<Self, String> {
        let provider = provider();
        let why = Arc::new(Mutex::new(None));
        let mismatch = Arc::new(AtomicBool::new(false));
        let chain = if pin.chain {
            Some(chain_verifier(ca_pem)?)
        } else {
            None
        };
        let v = PinVerifier {
            pin: pin.clone(),
            chain,
            provider: provider.clone(),
            why: why.clone(),
            mismatch: mismatch.clone(),
        };
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("tls: {e}"))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(v))
            .with_no_client_auth();
        Ok(PinnedConnector {
            pin,
            config: Arc::new(config),
            why,
            mismatch,
        })
    }

    fn is_pinned(&self, uri: &ureq::http::Uri) -> bool {
        if uri.scheme_str() != Some("https") {
            return false;
        }
        // `http::Uri::host` keeps an IPv6 address's brackets; add them if
        // a version ever drops them.
        let host = match uri.host() {
            Some(h) if h.contains(':') && !h.starts_with('[') => format!("[{h}]"),
            Some(h) => h.to_string(),
            None => return false,
        };
        let Some(h) = norm_host(&host) else {
            return false;
        };
        h == self.pin.host && uri.port_u16().unwrap_or(443) == self.pin.port
    }
}

impl<In: UTransport> Connector<In> for PinnedConnector {
    type Out = Either<In, PinnedTls>;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        let Some(t) = chained else {
            return Ok(None);
        };
        if !details.needs_tls() || t.is_tls() || !self.is_pinned(details.uri) {
            return Ok(Some(Either::A(t)));
        }
        let name = server_name(self.pin.bare_host())
            .map_err(|e| ureq::Error::Io(std::io::Error::other(e)))?;
        let mut conn = ClientConnection::new(self.config.clone(), name)
            .map_err(|e| ureq::Error::Io(std::io::Error::other(e)))?;
        let mut sock = TransportAdapter::new(t.boxed(), details.current_time.clone());
        sock.set_timeout(details.timeout);
        *self.why.lock().expect("why lock") = None;
        self.mismatch.store(false, Ordering::SeqCst);
        if let Err(e) = conn.complete_io(&mut sock) {
            let why = self.why.lock().expect("why lock").take();
            return Err(ureq::Error::Io(match why {
                Some(text) => std::io::Error::other(PinRefusal {
                    text,
                    mismatch: self.mismatch.load(Ordering::SeqCst),
                }),
                None => std::io::Error::other(e.to_string()),
            }));
        }
        let buffers = LazyBuffers::new(
            details.config.input_buffer_size(),
            details.config.output_buffer_size(),
        );
        Ok(Some(Either::B(PinnedTls {
            buffers,
            stream: StreamOwned { conn, sock },
        })))
    }
}

/// A TLS connection to the pinned origin.
pub struct PinnedTls {
    buffers: LazyBuffers,
    stream: StreamOwned<ClientConnection, TransportAdapter>,
}

impl std::fmt::Debug for PinnedTls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PinnedTls").finish()
    }
}

impl UTransport for PinnedTls {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        self.stream.get_mut().set_timeout(timeout);
        let output = &self.buffers.output()[..amount];
        self.stream.write_all(output)?;
        Ok(())
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        self.stream.get_mut().set_timeout(timeout);
        let input = self.buffers.input_append_buf();
        let amount = self.stream.read(input)?;
        self.buffers.input_appended(amount);
        Ok(amount > 0)
    }

    fn is_open(&mut self) -> bool {
        self.stream.get_mut().get_mut().is_open()
    }

    fn is_tls(&self) -> bool {
        true
    }
}

// ------------------------------------------------------------- probe

/// Records what the server presents, then ends the handshake. Nothing is
/// trusted from a probe: [`classify`] decides, and the real connection
/// verifies everything again (and the handshake signature).
#[derive(Debug)]
struct Capture {
    got: Mutex<Option<Presented>>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Capture {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        *self.got.lock().expect("capture lock") = Some(Presented {
            leaf: end_entity.as_ref().to_vec(),
            intermediates: intermediates.iter().map(|c| c.as_ref().to_vec()).collect(),
        });
        Err(rustls::Error::General("probe only".into()))
    }

    fn verify_tls12_signature(
        &self,
        _m: &[u8],
        _c: &CertificateDer<'_>,
        _d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("probe only".into()))
    }

    fn verify_tls13_signature(
        &self,
        _m: &[u8],
        _c: &CertificateDer<'_>,
        _d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("probe only".into()))
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Connect to `host:port` (a URL host) and return the certificates it
/// presents. No token, no HTTP.
pub fn probe(host: &str, port: u16) -> Result<Presented, String> {
    let b = bare(host);
    let addrs: Vec<_> = (b, port)
        .to_socket_addrs()
        .map_err(|e| format!("{host}: {e}"))?
        .collect();
    let mut last = format!("{host}: no address");
    let mut tcp = None;
    for a in addrs {
        match std::net::TcpStream::connect_timeout(&a, Duration::from_secs(10)) {
            Ok(s) => {
                tcp = Some(s);
                break;
            }
            Err(e) => last = format!("{host}:{port}: {e}"),
        }
    }
    let mut tcp = tcp.ok_or(last)?;
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(10)));
    let provider = provider();
    let cap = Arc::new(Capture {
        got: Mutex::new(None),
        provider: provider.clone(),
    });
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("tls: {e}"))?
        .dangerous()
        .with_custom_certificate_verifier(cap.clone())
        .with_no_client_auth();
    let mut conn = ClientConnection::new(Arc::new(config), server_name(b)?)
        .map_err(|e| format!("tls: {e}"))?;
    let res = conn.complete_io(&mut tcp);
    let got = cap.got.lock().expect("capture lock").take();
    match (got, res) {
        (Some(p), _) => Ok(p),
        (None, Err(e)) => Err(format!("{host}:{port}: TLS: {e}")),
        (None, Ok(_)) => Err(format!("{host}:{port}: no certificate")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins_are_normalised() {
        assert_eq!(
            https_origin("https://S.Example.test:8443/x"),
            Some(("s.example.test".into(), 8443))
        );
        assert_eq!(
            https_origin("https://[0:0::1]:9"),
            Some(("[::1]".into(), 9))
        );
        assert_eq!(https_origin("https://h"), Some(("h".into(), 443)));
        assert_eq!(https_origin("http://h"), None);
        assert_eq!(https_origin("https://u@h"), None);
        assert_eq!(https_origin("https://h:0"), None);
        let fp = format!("sha256/{}", "AB".repeat(32));
        assert_eq!(parse_fingerprint(&fp), Some([0xab; 32]));
        assert_eq!(fingerprint(&[0xab; 32]), fp.to_ascii_lowercase());
        assert_eq!(parse_fingerprint("sha256/abc"), None);
        assert_eq!(
            parse_fingerprint(&format!("sha1/{}", "ab".repeat(32))),
            None
        );
        assert_eq!(colon_hex(&[0xab, 0x01]), "AB:01");
    }

    /// The refusal of another certificate at a pinned origin: on a loopback
    /// origin it names the quick start's cases; elsewhere it is unchanged.
    #[test]
    fn a_pinned_loopback_origin_names_the_quickstart() {
        let refusal = |server: &str| -> String {
            let pin = Pin::for_server(server, &fingerprint(&[0xab; 32]), false).unwrap();
            let v = PinVerifier {
                chain: None,
                provider: provider(),
                why: Arc::new(Mutex::new(None)),
                mismatch: Arc::new(AtomicBool::new(false)),
                pin: pin.clone(),
            };
            let name = server_name(pin.bare_host()).unwrap();
            let leaf = CertificateDer::from(vec![1u8, 2, 3]);
            assert!(
                v.verify_server_cert(&leaf, &[], &name, &[], UnixTime::now())
                    .is_err()
            );
            v.why.lock().unwrap().clone().unwrap()
        };
        let got = fingerprint(&sha256(&[1, 2, 3]));
        let pinned = fingerprint(&[0xab; 32]);
        assert_eq!(
            refusal("https://search.example.test:8443"),
            format!(
                "the server's certificate ({got}) is not the one pinned by lfrg setup ({pinned}); if \
                 your operator renewed it, run `lfrg setup --repin <new pin>`, then restart your \
                 agent (a running lfrg mcp keeps the pin it started with)"
            )
        );
        for (server, origin) in [
            ("https://127.0.0.1:8765", "https://127.0.0.1:8765"),
            ("https://localhost:9", "https://localhost:9"),
            ("https://[::1]:8765", "https://[::1]:8765"),
        ] {
            assert_eq!(
                refusal(server),
                format!(
                    "{origin}: the server there is not the one lfrg was set up for (its \
                     certificate {got} is not the pinned {pinned}); nothing was sent. If this is \
                     a lanternfish quick start: start it (lanternfish-quickstart start); if it is \
                     running, another program holds this port. If the server's certificate was \
                     renewed: run `lfrg setup --repin <new pin>`, or, for a quick start, \
                     `lanternfish-quickstart start` rewrites lfrg's files; then restart your \
                     agent, which keeps the certificate it started with."
                ),
                "{server}"
            );
        }
    }
}
