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
