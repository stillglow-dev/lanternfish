//! Test PKI and an HTTPS client for the listener tests (threat model G1).
//!
//! Every certificate and key is generated in the test with rcgen (ring)
//! into a temporary directory; nothing is committed. Keys are written
//! 0600, certificates 0644. The client is blocking rustls on ring and
//! speaks only to 127.0.0.1.

#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, DnType, IsCa, KeyPair, KeyUsagePurpose,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};

/// A test CA, a server leaf it signed and a client leaf it signed.
#[derive(Debug)]
pub struct Pki {
    pub ca: PathBuf,
    pub cert: PathBuf,
    pub key: PathBuf,
    pub client_cert: PathBuf,
    pub client_key: PathBuf,
    /// A second, unrelated CA (for "wrong trust anchor" cases).
    pub other_ca: PathBuf,
    /// A key that is not the server leaf's.
    pub other_key: PathBuf,
}

fn write(p: &Path, body: &str, mode: u32) {
    std::fs::write(p, body).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn ca(name: &str) -> CertifiedIssuer<'static, KeyPair> {
    let mut p = CertificateParams::new(Vec::<String>::new()).unwrap();
    p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    p.distinguished_name
        .push(DnType::CommonName, format!("lanternfish test CA {name}"));
    CertifiedIssuer::self_signed(p, KeyPair::generate().unwrap()).unwrap()
}

/// Generate the PKI under `dir`. `sans` are the server leaf's names (an
/// IP literal becomes an IP SAN).
pub fn pki(dir: &Path, sans: &[&str]) -> Pki {
    std::fs::create_dir_all(dir).unwrap();
    let root = ca("one");
    let server_key = KeyPair::generate().unwrap();
    let mut sp =
        CertificateParams::new(sans.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap();
    sp.distinguished_name
        .push(DnType::CommonName, "lanternfish test server");
    let server = sp.signed_by(&server_key, &root).unwrap();
    let client_key = KeyPair::generate().unwrap();
    let mut cp = CertificateParams::new(vec!["client.example.test".to_string()]).unwrap();
    cp.distinguished_name
        .push(DnType::CommonName, "lanternfish test client");
    let client = cp.signed_by(&client_key, &root).unwrap();
    let other = ca("two");
    let pki = Pki {
        ca: dir.join("ca.pem"),
        cert: dir.join("server.pem"),
        key: dir.join("server.key"),
        client_cert: dir.join("client.pem"),
        client_key: dir.join("client.key"),
        other_ca: dir.join("other-ca.pem"),
        other_key: dir.join("other.key"),
    };
    write(&pki.ca, &root.pem(), 0o644);
    write(&pki.cert, &server.pem(), 0o644);
    write(&pki.key, &server_key.serialize_pem(), 0o600);
    write(&pki.client_cert, &client.pem(), 0o644);
    write(&pki.client_key, &client_key.serialize_pem(), 0o600);
    write(&pki.other_ca, &other.pem(), 0o644);
    write(
        &pki.other_key,
        &KeyPair::generate().unwrap().serialize_pem(),
        0o600,
    );
    pki
}

fn certs(p: &Path) -> Vec<CertificateDer<'static>> {
    CertificateDer::pem_file_iter(p)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

/// A client that trusts `ca` only, optionally presenting a client
/// certificate.
pub fn client_config(ca: &Path, client: Option<(&Path, &Path)>) -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    for c in certs(ca) {
        roots.add(c).unwrap();
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let b = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots);
    let cfg = match client {
        None => b.with_no_client_auth(),
        Some((c, k)) => b
            .with_client_auth_cert(certs(c), PrivateKeyDer::from_pem_file(k).unwrap())
            .unwrap(),
    };
    Arc::new(cfg)
}

/// A parsed response.
#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    pub head: String,
    pub body: Vec<u8>,
}

fn parse(raw: &[u8]) -> Option<Reply> {
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8(raw[..end].to_vec()).ok()?;
    let status = head.split(' ').nth(1)?.parse().ok()?;
    let mut body = raw[end + 4..].to_vec();
    if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        let mut out = Vec::new();
        let mut b = &body[..];
        loop {
            let nl = b.windows(2).position(|w| w == b"\r\n")?;
            let n = usize::from_str_radix(std::str::from_utf8(&b[..nl]).ok()?.trim(), 16).ok()?;
            b = &b[nl + 2..];
            if n == 0 {
                break;
            }
            out.extend_from_slice(&b[..n]);
            b = &b[n + 2..];
        }
        body = out;
    }
    Some(Reply { status, head, body })
}

fn raw_request(host: &str, method: &str, path: &str, token: Option<&str>, body: &[u8]) -> Vec<u8> {
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    if let Some(t) = token {
        req.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    req.push_str(
        "Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\n",
    );
    req.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    let mut out = req.into_bytes();
    out.extend_from_slice(body);
    out
}

/// One HTTPS request to `addr` (server name `name` for SNI and the
/// certificate check, `host` for the `Host` header).
#[allow(clippy::too_many_arguments)]
pub fn https(
    addr: &str,
    name: &str,
    host: &str,
    cfg: Arc<rustls::ClientConfig>,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: &[u8],
) -> std::io::Result<Reply> {
    let tcp = TcpStream::connect(addr)?;
    tcp.set_read_timeout(Some(Duration::from_secs(60)))?;
    let sn = ServerName::try_from(name.to_string()).unwrap();
    let conn = rustls::ClientConnection::new(cfg, sn).map_err(std::io::Error::other)?;
    let mut s = rustls::StreamOwned::new(conn, tcp);
    s.write_all(&raw_request(host, method, path, token, body))?;
    s.flush()?;
    let mut raw = Vec::new();
    match s.read_to_end(&mut raw) {
        Ok(_) => {}
        // A peer that closes without close_notify after a full response.
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof && !raw.is_empty() => {}
        Err(e) => return Err(e),
    }
    parse(&raw).ok_or_else(|| std::io::Error::other("no HTTP response"))
}

/// One plaintext request; whatever came back (possibly nothing).
pub fn plain_raw(addr: &str, method: &str, path: &str, token: Option<&str>) -> Vec<u8> {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let _ = s.write_all(&raw_request(addr, method, path, token, b""));
    let mut raw = Vec::new();
    let _ = s.read_to_end(&mut raw);
    raw
}
