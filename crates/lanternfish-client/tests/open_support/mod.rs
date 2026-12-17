//! Shared by the `open_*` tests: self-signed certificates, and TLS servers
//! on 127.0.0.1 whose raw answers and way of closing a test chooses.

#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lanternfish_client::pin::{Pin, fingerprint, sha256};
use lanternfish_client::transport::{HttpTransport, Tls};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

/// A certificate and its key.
pub struct Cert {
    pub der: CertificateDer<'static>,
    pub key: PrivateKeyDer<'static>,
}

/// A self-signed server certificate for 127.0.0.1.
pub fn loopback_cert() -> Cert {
    let key = rcgen::KeyPair::generate().unwrap();
    let mut p = rcgen::CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
    p.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    let c = p.self_signed(&key).unwrap();
    Cert {
        der: c.der().clone(),
        key: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
    }
}

/// `sha256/<hex>` of `c`.
pub fn pin_of(c: &Cert) -> String {
    fingerprint(&sha256(c.der.as_ref()))
}

pub fn server_config(c: &Cert) -> Arc<rustls::ServerConfig> {
    Arc::new(
        rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![c.der.clone()], c.key.clone_key())
        .unwrap(),
    )
}

/// How a scripted answer ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// TLS `close_notify`, then the TCP close.
    Notify,
    /// The TCP close with no `close_notify`.
    NoNotify,
    /// Nothing more, and the connection stays open for a minute.
    Hang,
}

/// What a scripted server writes for one request.
#[derive(Debug, Clone)]
pub struct Script {
    pub bytes: Vec<u8>,
    pub end: End,
}

pub fn script(bytes: impl Into<Vec<u8>>, end: End) -> Script {
    Script {
        bytes: bytes.into(),
        end,
    }
}

type Handler = dyn Fn(&str) -> Script + Send + Sync;

/// A TLS server on 127.0.0.1 that answers each connection's first request
/// with a script; it records each request head.
pub struct Scripted {
    pub port: u16,
    pub cert: Cert,
    pub heads: Arc<Mutex<Vec<String>>>,
    /// TCP connections accepted.
    pub conns: Arc<Mutex<usize>>,
}

impl Scripted {
    pub fn url(&self) -> String {
        format!("https://127.0.0.1:{}", self.port)
    }
    pub fn pin(&self) -> String {
        pin_of(&self.cert)
    }
}

fn read_head(s: &mut impl Read) -> Option<String> {
    let mut buf = Vec::new();
    let mut b = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if s.read(&mut b).ok()? == 0 {
            return None;
        }
        buf.push(b[0]);
        if buf.len() > 64 << 10 {
            return None;
        }
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

pub fn scripted(handler: impl Fn(&str) -> Script + Send + Sync + 'static) -> Scripted {
    let cert = loopback_cert();
    let config = server_config(&cert);
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let conns = Arc::new(Mutex::new(0usize));
    let handler: Arc<Handler> = Arc::new(handler);
    let (h2, c2) = (heads.clone(), conns.clone());
    std::thread::spawn(move || {
        for tcp in l.incoming() {
            let Ok(tcp) = tcp else { continue };
            *c2.lock().unwrap() += 1;
            let (config, heads, handler) = (config.clone(), h2.clone(), handler.clone());
            std::thread::spawn(move || serve_one(tcp, config, &heads, handler.as_ref()));
        }
    });
    Scripted {
        port,
        cert,
        heads,
        conns,
    }
}

fn serve_one(
    tcp: TcpStream,
    config: Arc<rustls::ServerConfig>,
    heads: &Mutex<Vec<String>>,
    handler: &Handler,
) {
    let Ok(conn) = rustls::ServerConnection::new(config) else {
        return;
    };
    let mut s = rustls::StreamOwned::new(conn, tcp);
    let Some(head) = read_head(&mut s) else {
        return;
    };
    heads.lock().unwrap().push(head.clone());
    let sc = handler(&head);
    let _ = s.write_all(&sc.bytes).and_then(|_| s.flush());
    match sc.end {
        End::Notify => {
            s.conn.send_close_notify();
            let _ = s.flush();
            let _ = s.sock.shutdown(std::net::Shutdown::Both);
        }
        End::NoNotify => {
            let _ = s.sock.shutdown(std::net::Shutdown::Both);
        }
        End::Hang => std::thread::sleep(Duration::from_secs(60)),
    }
}

/// A transport pinned to `server` with `pin`, with `timeout`.
pub fn pinned(server: &str, pin: &str, timeout: Duration) -> HttpTransport {
    HttpTransport::with_tls_timeout(
        &Tls {
            ca_pem: None,
            pin: Some(Pin::for_server(server, pin, false).unwrap()),
        },
        timeout,
    )
    .unwrap()
}

// ------------------------------------------------------------ the real UI

/// A TLS terminator on 127.0.0.1 that passes bytes unchanged to a
/// backend, whose certificate and backend a test can swap. It records the
/// plaintext the client sent.
pub struct Term {
    pub port: u16,
    pub config: Arc<Mutex<Arc<rustls::ServerConfig>>>,
    /// The backend's address, and a generation that closes connections to
    /// an older backend.
    pub backend: Arc<Mutex<(String, u64)>>,
    /// Every byte clients sent, decrypted.
    pub plain: Arc<Mutex<Vec<u8>>>,
}

impl Term {
    pub fn url(&self) -> String {
        format!("https://127.0.0.1:{}", self.port)
    }
    pub fn swap_backend(&self, addr: &str) {
        let mut b = self.backend.lock().unwrap();
        b.0 = addr.to_string();
        b.1 += 1;
    }
    pub fn plain_text(&self) -> String {
        String::from_utf8_lossy(&self.plain.lock().unwrap()).into_owned()
    }
    pub fn count(&self, needle: &str) -> usize {
        self.plain_text().matches(needle).count()
    }
}

pub fn terminator(cert: &Cert) -> Term {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let config = Arc::new(Mutex::new(server_config(cert)));
    let backend = Arc::new(Mutex::new((String::new(), 0u64)));
    let plain = Arc::new(Mutex::new(Vec::new()));
    let (c2, b2, p2) = (config.clone(), backend.clone(), plain.clone());
    std::thread::spawn(move || {
        for tcp in l.incoming() {
            let Ok(tcp) = tcp else { continue };
            let (cfg, b, p) = (c2.lock().unwrap().clone(), b2.clone(), p2.clone());
            std::thread::spawn(move || pipe(tcp, cfg, &b, &p));
        }
    });
    Term {
        port,
        config,
        backend,
        plain,
    }
}

fn quiet(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

fn pipe(
    tcp: TcpStream,
    cfg: Arc<rustls::ServerConfig>,
    backend: &Mutex<(String, u64)>,
    plain: &Mutex<Vec<u8>>,
) {
    let (addr, generation) = backend.lock().unwrap().clone();
    let tick = Some(Duration::from_millis(3));
    tcp.set_read_timeout(tick).unwrap();
    let Ok(conn) = rustls::ServerConnection::new(cfg) else {
        return;
    };
    let mut tls = rustls::StreamOwned::new(conn, tcp);
    let mut back: Option<TcpStream> = None;
    let mut buf = vec![0u8; 64 << 10];
    loop {
        if backend.lock().unwrap().1 != generation {
            tls.conn.send_close_notify();
            let _ = tls.flush();
            let _ = tls.sock.shutdown(std::net::Shutdown::Both);
            return;
        }
        match tls.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                plain.lock().unwrap().extend_from_slice(&buf[..n]);
                if back.is_none() {
                    let Ok(b) = TcpStream::connect(&addr) else {
                        return;
                    };
                    b.set_read_timeout(tick).unwrap();
                    back = Some(b);
                }
                if back.as_mut().unwrap().write_all(&buf[..n]).is_err() {
                    return;
                }
            }
            Err(e) if quiet(&e) => {}
            Err(_) => return,
        }
        if let Some(b) = back.as_mut() {
            match b.read(&mut buf) {
                Ok(0) => {
                    tls.conn.send_close_notify();
                    let _ = tls.flush();
                    return;
                }
                Ok(n) => {
                    // Write whole, whatever the socket's read timeout.
                    let mut at = 0;
                    while at < n {
                        match tls.write(&buf[at..n]) {
                            Ok(k) => at += k,
                            Err(e) if quiet(&e) => {}
                            Err(_) => return,
                        }
                    }
                    loop {
                        match tls.flush() {
                            Ok(()) => break,
                            Err(e) if quiet(&e) => {}
                            Err(_) => return,
                        }
                    }
                }
                Err(e) if quiet(&e) => {}
                Err(_) => return,
            }
        }
    }
}

/// A client home: `XDG_CONFIG_HOME` with a pinned `client.toml` for
/// `server` and a bound token file.
pub struct Home {
    pub dir: tempfile::TempDir,
    pub server: String,
    pub pin: String,
}

impl Home {
    pub fn config(&self) -> std::path::PathBuf {
        self.dir.path().join("config").join("lanternfish")
    }
    pub fn token_file(&self) -> std::path::PathBuf {
        self.config().join("token")
    }
    pub fn vars(&self) -> Vec<(String, String)> {
        vec![
            (
                "XDG_CONFIG_HOME".into(),
                self.dir.path().join("config").display().to_string(),
            ),
            ("HOME".into(), self.dir.path().display().to_string()),
        ]
    }
    pub fn env(&self) -> lanternfish_client::open::session::Env {
        let v = self.vars();
        let r: Vec<(&str, &str)> = v.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        lanternfish_client::open::session::Env::from_vars(&r)
    }
    /// Write the token file (bound to this server and pin) in place, by
    /// rename.
    pub fn write_token(&self, token: &str) {
        let text = format!(
            "{token}\n{}\n",
            lanternfish_client::auth::binding_line(&self.server, &self.pin)
        );
        write_private(&self.token_file(), text.as_bytes());
    }
    pub fn write_toml(&self, server: &str, pin: &str) {
        let t = format!(
            "server = \"{server}\"\ntoken_file = \"{}\"\npin = \"{pin}\"\n",
            self.token_file().display()
        );
        write_private(&self.config().join("client.toml"), t.as_bytes());
    }
}

pub fn write_private(p: &std::path::Path, b: &[u8]) {
    use std::os::unix::fs::PermissionsExt;
    let tmp = p.with_extension("tmp");
    std::fs::write(&tmp, b).unwrap();
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::rename(&tmp, p).unwrap();
}

pub fn home(server: &str, pin: &str, token: &str) -> Home {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let h = Home {
        dir,
        server: server.to_string(),
        pin: pin.to_string(),
    };
    std::fs::create_dir_all(h.config()).unwrap();
    for d in [h.dir.path().join("config"), h.config()] {
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    h.write_token(token);
    h.write_toml(server, pin);
    h
}

// ------------------------------------------------------------ the browser

/// Send `raw` to `addr` and read everything back.
pub fn send_to(addr: &str, raw: &[u8]) -> Vec<u8> {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let _ = s.write_all(raw);
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    out
}

#[derive(Debug, Clone)]
pub struct Resp {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub raw: Vec<u8>,
}

impl Resp {
    pub fn header(&self, n: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == n)
            .map(|(_, v)| v.as_str())
    }
    pub fn all(&self, n: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(k, _)| k == n)
            .map(|(_, v)| v.as_str())
            .collect()
    }
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
    pub fn titled(&self, title: &str) -> bool {
        self.text()
            .contains(&format!("<title>lfrg open: {title}</title>"))
    }
}

pub fn parse(raw: Vec<u8>) -> Resp {
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or_else(|| panic!("no head in {:?}", String::from_utf8_lossy(&raw)))
        + 4;
    let head = String::from_utf8_lossy(&raw[..end - 4]).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    Resp {
        status,
        headers,
        body: raw[end..].to_vec(),
        raw: raw.clone(),
    }
}

/// The page with every form field `csrf` value replaced (it is masked
/// afresh on every render).
pub fn unmasked(b: &[u8]) -> String {
    let s = String::from_utf8_lossy(b).into_owned();
    let pat = "name=\"csrf\" value=\"";
    let mut out = String::new();
    let mut rest = s.as_str();
    while let Some(i) = rest.find(pat) {
        out.push_str(&rest[..i + pat.len()]);
        rest = &rest[i + pat.len()..];
        let j = rest.find('"').unwrap_or(rest.len());
        out.push_str("CSRF");
        rest = &rest[j..];
    }
    out.push_str(rest);
    out
}
