//! OIDC test helpers: signing keys (RSA from TEST-ONLY fixtures, P-256
//! generated per run with ring), token minting, an in-memory key set
//! fetcher, and a localhost TLS server for the https tests. No network
//! beyond 127.0.0.1.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lanternfish_daemon::oidc::b64;
use lanternfish_daemon::oidc::jwks::{Fetched, JwksFetch};
use ring::rand::SystemRandom;
use ring::signature::{
    self, ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair, RsaKeyPair,
    RsaPublicKeyComponents,
};
use serde_json::{Value, json};

pub const RSA_A: &[u8] = include_bytes!("../fixtures/oidc/rsa-a.pk8");
pub const RSA_B: &[u8] = include_bytes!("../fixtures/oidc/rsa-b.pk8");
pub const CA_PEM: &[u8] = include_bytes!("../fixtures/oidc/tls/ca.pem");
pub const SERVER_CRT: &[u8] = include_bytes!("../fixtures/oidc/tls/server.crt.der");
pub const SERVER_KEY: &[u8] = include_bytes!("../fixtures/oidc/tls/server.key.der");
pub const WEAK_JWK: &[u8] = include_bytes!("../fixtures/oidc/rsa-1024.jwk.json");

/// A signing key and its kid.
pub enum Signer {
    Rsa(RsaKeyPair, String),
    Ec(EcdsaKeyPair, String),
}

impl Signer {
    pub fn rsa(pk8: &[u8], kid: &str) -> Signer {
        Signer::Rsa(RsaKeyPair::from_pkcs8(pk8).unwrap(), kid.into())
    }

    pub fn ec(kid: &str) -> Signer {
        let rng = SystemRandom::new();
        let pk8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        Signer::Ec(
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pk8.as_ref(), &rng).unwrap(),
            kid.into(),
        )
    }

    pub fn kid(&self) -> &str {
        match self {
            Signer::Rsa(_, k) | Signer::Ec(_, k) => k,
        }
    }

    pub fn alg(&self) -> &'static str {
        match self {
            Signer::Rsa(..) => "RS256",
            Signer::Ec(..) => "ES256",
        }
    }

    /// The public JWK.
    pub fn jwk(&self) -> Value {
        match self {
            Signer::Rsa(kp, kid) => {
                let c = RsaPublicKeyComponents::<Vec<u8>>::from(kp.public());
                json!({"kty":"RSA","kid":kid,"use":"sig","alg":"RS256",
                       "n": b64::encode(&c.n), "e": b64::encode(&c.e)})
            }
            Signer::Ec(kp, kid) => {
                let p = kp.public_key().as_ref();
                json!({"kty":"EC","crv":"P-256","kid":kid,"use":"sig",
                       "x": b64::encode(&p[1..33]), "y": b64::encode(&p[33..65])})
            }
        }
    }

    /// Sign `signing_input` with this key's algorithm.
    pub fn sign_raw(&self, msg: &[u8]) -> Vec<u8> {
        let rng = SystemRandom::new();
        match self {
            Signer::Rsa(kp, _) => {
                let mut sig = vec![0; kp.public().modulus_len()];
                kp.sign(&signature::RSA_PKCS1_SHA256, &rng, msg, &mut sig)
                    .unwrap();
                sig
            }
            Signer::Ec(kp, _) => kp.sign(&rng, msg).unwrap().as_ref().to_vec(),
        }
    }

    /// A compact JWS of `header` (JSON text) and `payload` (JSON text).
    pub fn token_raw(&self, header: &str, payload: &str) -> String {
        let input = format!(
            "{}.{}",
            b64::encode(header.as_bytes()),
            b64::encode(payload.as_bytes())
        );
        let sig = self.sign_raw(input.as_bytes());
        format!("{input}.{}", b64::encode(&sig))
    }

    /// A token with the standard header (`alg`, `kid`, `typ: JWT`).
    pub fn token(&self, payload: &Value) -> String {
        let h = json!({"alg": self.alg(), "kid": self.kid(), "typ": "JWT"});
        self.token_raw(&h.to_string(), &payload.to_string())
    }
}

pub fn jwks(signers: &[&Signer]) -> Vec<u8> {
    serde_json::to_vec(&json!({"keys": signers.iter().map(|s| s.jwk()).collect::<Vec<_>>()}))
        .unwrap()
}

/// An in-memory key set source that counts fetches.
#[derive(Debug, Default)]
pub struct FakeFetch {
    pub body: Mutex<Option<Vec<u8>>>,
    pub max_age: Mutex<Option<u64>>,
    pub calls: AtomicUsize,
    /// Each fetch takes this long (a slow provider).
    pub delay: Mutex<Duration>,
    /// A fetch does not answer while this is set (a provider the test
    /// holds back).
    pub hold: AtomicBool,
}

impl FakeFetch {
    pub fn serving(body: Vec<u8>) -> Arc<FakeFetch> {
        let f = FakeFetch::default();
        *f.body.lock().unwrap() = Some(body);
        Arc::new(f)
    }
    pub fn set(&self, body: Option<Vec<u8>>) {
        *self.body.lock().unwrap() = body;
    }
    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl JwksFetch for FakeFetch {
    fn fetch(&self) -> Result<Fetched, &'static str> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        while self.hold.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let d = *self.delay.lock().unwrap();
        if !d.is_zero() {
            std::thread::sleep(d);
        }
        match self.body.lock().unwrap().clone() {
            Some(body) => Ok(Fetched {
                body,
                max_age: *self.max_age.lock().unwrap(),
            }),
            None => Err("fake_down"),
        }
    }
}

/// A route of the TLS server: `(status, extra headers, body)`.
pub type Route = (u16, Vec<(String, String)>, Vec<u8>);

/// Recorded requests: `(head, body)`.
pub type Requests = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

/// A localhost https server (rustls on ring, the TEST-ONLY leaf) serving
/// fixed routes, recording every request path.
pub struct TlsServer {
    pub addr: String,
    pub routes: Arc<Mutex<BTreeMap<String, Route>>>,
    pub seen: Arc<Mutex<Vec<String>>>,
    /// Every request: `(head, body)` (the body read by `Content-Length`).
    pub requests: Requests,
    /// Paths whose answer waits while they are held (a hanging provider).
    pub held: Held,
    stop: Arc<AtomicBool>,
}

/// Held paths and the condition variable that releases them.
pub type Held = Arc<(
    Mutex<std::collections::BTreeSet<String>>,
    std::sync::Condvar,
)>;

impl TlsServer {
    pub fn start() -> TlsServer {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let cfg = Arc::new(
            rustls::ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![CertificateDer::from(SERVER_CRT.to_vec())],
                    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(SERVER_KEY.to_vec())),
                )
                .unwrap(),
        );
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.set_nonblocking(true).unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let routes: Arc<Mutex<BTreeMap<String, Route>>> = Arc::default();
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let requests: Requests = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));
        let held: Held = Arc::default();
        let (r, s, st, rq) = (routes.clone(), seen.clone(), stop.clone(), requests.clone());
        let hd = held.clone();
        std::thread::spawn(move || {
            while !st.load(Ordering::SeqCst) {
                match l.accept() {
                    Ok((tcp, _)) => {
                        let (cfg, r, s, rq) = (cfg.clone(), r.clone(), s.clone(), rq.clone());
                        let hd = hd.clone();
                        std::thread::spawn(move || serve_one(cfg, tcp, &r, &s, &rq, &hd));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        TlsServer {
            addr,
            routes,
            seen,
            requests,
            held,
            stop,
        }
    }

    /// Hold (`true`) or release the answers to `path`.
    pub fn hold(&self, path: &str, on: bool) {
        let mut h = self.held.0.lock().unwrap();
        if on {
            h.insert(path.to_string());
        } else {
            h.remove(path);
        }
        self.held.1.notify_all();
    }

    pub fn origin(&self) -> String {
        format!("https://{}", self.addr)
    }

    pub fn route(&self, path: &str, status: u16, headers: &[(&str, &str)], body: Vec<u8>) {
        self.routes.lock().unwrap().insert(
            path.to_string(),
            (
                status,
                headers
                    .iter()
                    .map(|(a, b)| (a.to_string(), b.to_string()))
                    .collect(),
                body,
            ),
        );
    }

    pub fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }

    /// Every request so far: `(head, body)`.
    pub fn requests(&self) -> Vec<(String, Vec<u8>)> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for TlsServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn serve_one(
    cfg: Arc<rustls::ServerConfig>,
    tcp: TcpStream,
    routes: &Mutex<BTreeMap<String, Route>>,
    seen: &Mutex<Vec<String>>,
    requests: &Mutex<Vec<(String, Vec<u8>)>>,
    held: &Held,
) {
    tcp.set_nonblocking(false).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let conn = rustls::ServerConnection::new(cfg).unwrap();
    let mut s = rustls::StreamOwned::new(conn, tcp);
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        match s.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let end = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    let head = String::from_utf8_lossy(&buf[..end]).to_string();
    let want = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    let mut body = buf[end..].to_vec();
    while body.len() < want {
        match s.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
        }
    }
    let path = head.split(' ').nth(1).unwrap_or("").to_string();
    seen.lock().unwrap().push(path.clone());
    requests.lock().unwrap().push((head.clone(), body));
    {
        let mut h = held.0.lock().unwrap();
        while h.contains(&path) {
            h = held.1.wait(h).unwrap();
        }
    }
    let (status, headers, body) =
        routes
            .lock()
            .unwrap()
            .get(&path)
            .cloned()
            .unwrap_or((404, vec![], b"not found".to_vec()));
    let mut resp = format!(
        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/json\r\n",
        body.len()
    );
    for (k, v) in headers {
        resp.push_str(&format!("{k}: {v}\r\n"));
    }
    resp.push_str("\r\n");
    let _ = s.write_all(resp.as_bytes());
    let _ = s.write_all(&body);
    let _ = s.flush();
    s.conn.send_close_notify();
    let _ = s.flush();
}

/// A minimal OIDC daemon config fragment (`[auth.oidc]` and friends) for
/// `Config::parse`. `extra` is appended to `[auth.oidc]`.
pub fn config_toml(data: &str, issuer: &str, extra: &str, rest: &str) -> String {
    format!(
        r#"
data_dir = "{data}"
roles = ["serve"]

[serve]
listen = "127.0.0.1:0"

[auth]
mode = "oidc"

[auth.oidc]
issuer = "{issuer}"
audience = "lanternfish"
principal_prefix = "oidc:"
{extra}

[[host]]
id = "ga"
kind = "gitea"
base_url = "https://gitea.example.test"

{rest}
"#
    )
}
