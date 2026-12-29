//! `lfrg setup` and `lfrg mcp` (design `docs/design/lfrg-mcp.md`; R124
//! §2.2, R-H1): the pin is checked before any token is sent, a CA or a
//! foreign name is refused, the pin applies to its own origin only,
//! nothing is written on a refusal, files are 0600, and the stdio bridge
//! forwards JSON-RPC to `/mcp` with errors that carry the request's id.
//! The token never appears in any output.
//!
//! TLS fixtures are in-process rustls servers on 127.0.0.1 with rcgen
//! certificates. `/v1/whoami` is R124 slice 1's and not built yet: the
//! fixture serves the shape team-eval.md §3.1 describes (a stub).

mod support;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};

use lanternfish_client::mcp::code;
use lanternfish_client::pin::{Pin, colon_hex, fingerprint, sha256};
use lanternfish_client::transport::{HttpTransport, Reply, Tls, Transport, TransportError};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use serde_json::{Value, json};
use support::*;

const TOK: &str = "lfe_Zm9vYmFyYmF6cXV4cXV1eHF1dXhxdXV4cXV1eHF1dXg";
const TOK2: &str = "lfe_b3RoZXJ0b2tlbm90aGVydG9rZW5vdGhlcnRva2VuMTI";

// ------------------------------------------------------------ certificates

struct Cert {
    der: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
    pem: String,
}

fn leaf_params(sans: &[&str]) -> rcgen::CertificateParams {
    let mut p =
        rcgen::CertificateParams::new(sans.iter().map(|s| s.to_string()).collect::<Vec<_>>())
            .unwrap();
    p.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    p
}

fn self_signed(sans: &[&str], ca: bool) -> Cert {
    let key = rcgen::KeyPair::generate().unwrap();
    let mut p = leaf_params(sans);
    if ca {
        p.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    }
    let c = p.self_signed(&key).unwrap();
    Cert {
        der: c.der().clone(),
        key: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
        pem: c.pem(),
    }
}

/// A self-signed leaf for `sans`, with `edit` applied to its parameters.
fn self_signed_with(sans: &[&str], edit: impl FnOnce(&mut rcgen::CertificateParams)) -> Cert {
    let key = rcgen::KeyPair::generate().unwrap();
    let mut p = leaf_params(sans);
    edit(&mut p);
    let c = p.self_signed(&key).unwrap();
    Cert {
        der: c.der().clone(),
        key: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
        pem: c.pem(),
    }
}

/// A CA, and a leaf it signed for `sans`.
fn ca_and_leaf(sans: &[&str]) -> (Cert, Cert) {
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let mut cp = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    cp.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    cp.distinguished_name
        .push(rcgen::DnType::CommonName, "test team CA");
    let ca_cert = cp.self_signed(&ca_key).unwrap();
    let ca_key_der = ca_key.serialize_der();
    let issuer = rcgen::Issuer::new(cp, ca_key);
    let key = rcgen::KeyPair::generate().unwrap();
    let leaf = leaf_params(sans).signed_by(&key, &issuer).unwrap();
    (
        Cert {
            der: ca_cert.der().clone(),
            key: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(ca_key_der)),
            pem: ca_cert.pem(),
        },
        Cert {
            der: leaf.der().clone(),
            key: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
            pem: leaf.pem(),
        },
    )
}

fn pin_of(c: &Cert) -> String {
    fingerprint(&sha256(c.der.as_ref()))
}

// ------------------------------------------------------------ TLS fixture

/// What one request looked like: request line, headers (lowercase), body.
#[derive(Debug, Clone)]
struct Req {
    line: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Req {
    fn header(&self, n: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == n)
            .map(|(_, v)| v.as_str())
    }
}

type Handler = dyn Fn(&Req) -> (u16, String) + Send + Sync;

/// A TLS server on 127.0.0.1 whose certificate can be swapped.
struct TlsServer {
    port: u16,
    config: Arc<Mutex<Arc<rustls::ServerConfig>>>,
    seen: Arc<Mutex<Vec<Req>>>,
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn server_config(
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Arc<rustls::ServerConfig> {
    Arc::new(
        rustls::ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .unwrap(),
    )
}

/// Presents `cert` but signs with another key.
#[derive(Debug)]
struct WrongKey(Arc<rustls::sign::CertifiedKey>);
impl rustls::server::ResolvesServerCert for WrongKey {
    fn resolve(
        &self,
        _: rustls::server::ClientHello<'_>,
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        Some(self.0.clone())
    }
}

fn wrong_key_config(cert: &Cert, other: &Cert) -> Arc<rustls::ServerConfig> {
    let key = rustls::crypto::ring::sign::any_supported_type(&other.key).unwrap();
    let ck = rustls::sign::CertifiedKey::new(vec![cert.der.clone()], key);
    Arc::new(
        rustls::ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(WrongKey(Arc::new(ck)))),
    )
}

fn read_req(s: &mut impl Read) -> Option<Req> {
    let mut buf = Vec::new();
    let mut b = [0u8; 4096];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        let n = s.read(&mut b).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&b[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let line = lines.next()?.to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let len: usize = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < len {
        let n = s.read(&mut b).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&b[..n]);
    }
    Some(Req {
        line,
        headers,
        body,
    })
}

fn tls_server(config: Arc<rustls::ServerConfig>, handler: Arc<Handler>) -> TlsServer {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let config = Arc::new(Mutex::new(config));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (cfg2, seen2) = (config.clone(), seen.clone());
    std::thread::spawn(move || {
        for tcp in l.incoming() {
            let Ok(tcp) = tcp else { continue };
            let cfg = cfg2.lock().unwrap().clone();
            let (seen, handler) = (seen2.clone(), handler.clone());
            std::thread::spawn(move || {
                let Ok(conn) = rustls::ServerConnection::new(cfg) else {
                    return;
                };
                let mut s = rustls::StreamOwned::new(conn, tcp);
                while let Some(req) = read_req(&mut s) {
                    let (status, body) = handler(&req);
                    seen.lock().unwrap().push(req);
                    let resp = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    if s.write_all(resp.as_bytes())
                        .and_then(|_| s.flush())
                        .is_err()
                    {
                        return;
                    }
                }
            });
        }
    });
    TlsServer { port, config, seen }
}

/// The R124 slice 1 shape of `GET /v1/whoami` (stub), and a JSON-RPC
/// echo on `/mcp`.
fn stub(whoami_status: u16) -> Arc<Handler> {
    stub_whoami(
        whoami_status,
        json!({"principal": "eval:jane\u{1b}[31m", "kind": "enrolled",
               "expires_at": "2027-01-15T00:00:00Z"}),
    )
}

/// [`stub`] with `body` as the 200 answer of `GET /v1/whoami`.
fn stub_whoami(whoami_status: u16, body: Value) -> Arc<Handler> {
    Arc::new(move |r: &Req| {
        if r.line.starts_with("GET /v1/whoami ") {
            if whoami_status != 200 {
                return (whoami_status, r#"{"error":{"code":"unauthorized"}}"#.into());
            }
            return (200, body.to_string());
        }
        if r.line.starts_with("POST /mcp ") {
            let v: Value = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
            return (
                200,
                json!({"jsonrpc": "2.0", "id": v["id"], "result": {"protocolVersion": "2025-06-18"}})
                    .to_string(),
            );
        }
        (404, "{}".into())
    })
}

// ------------------------------------------------------------ helpers

fn home() -> (tempfile::TempDir, Mem) {
    let dir = tmp();
    let mut sys = Mem::default();
    sys.env.insert(
        "XDG_CONFIG_HOME".into(),
        config_home(dir.path()).display().to_string(),
    );
    sys.env
        .insert("HOME".into(), dir.path().display().to_string());
    (dir, sys)
}

fn cfg_dir(dir: &Path) -> std::path::PathBuf {
    dir.join("config").join("lanternfish")
}

fn bundle(port: u16, pin: &str, token: &str) -> String {
    format!("lfe1:127.0.0.1:{port}:{pin}:{token}")
}

fn assert_no_token(r: &Ran, tokens: &[&str]) {
    for t in tokens {
        assert!(!r.out().contains(t), "token on stdout: {}", r.out());
        assert!(!r.err().contains(t), "token on stderr: {}", r.err());
        for (_, u, _) in &r.requests {
            assert!(!u.contains(t), "token in a URL");
        }
    }
}

fn nothing_written(dir: &Path) {
    let d = cfg_dir(dir);
    assert!(!d.join("client.toml").exists(), "client.toml written");
    assert!(!d.join("token").exists(), "token written");
}

fn mode(p: &Path) -> u32 {
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

fn lines(r: &Ran) -> Vec<Value> {
    r.out()
        .lines()
        .map(|l| serde_json::from_str(l).expect("one JSON value per line"))
        .collect()
}

fn mcp(sys: &mut Mem, input: &str) -> Ran {
    sys.input = std::io::Cursor::new(input.as_bytes().to_vec());
    lfrg_with(sys, &["mcp"])
}

// ------------------------------------------------------------ setup

/// R124 slice 1's real `GET /v1/whoami` shape (`server/src/http.rs`):
/// `kind` a lowercase string, `expires_at` unix milliseconds as a number,
/// or `null` for a config principal. lfrg prints the expiry as RFC 3339
/// UTC, never "no expiry" for a token that expires.
#[test]
fn setup_reads_the_slice_one_whoami_shape() {
    use lanternfish_server::principal::PrincipalKind;
    let kind = serde_json::to_value(PrincipalKind::User).unwrap();
    assert_eq!(kind, json!("user"), "kind serializes as a string");
    for (expires_at, want) in [
        (
            json!(1_800_000_000_000_i64),
            "expires 2027-01-15 (the last day, UTC; access ends 2027-01-15T08:00:00Z)",
        ),
        (
            json!(1_800_000_000_999_i64),
            "expires 2027-01-15 (the last day, UTC; access ends 2027-01-15T08:00:00Z)",
        ),
        // `principal add --until 2027-01-11`: the CLI says 2027-01-11 (P3).
        (
            json!(1_799_712_000_000_i64),
            "expires 2027-01-11 (the last day, UTC; access ends 2027-01-12T00:00:00Z)",
        ),
        (Value::Null, "no expiry"),
    ] {
        let c = self_signed(&["127.0.0.1", "localhost"], false);
        let srv = tls_server(
            server_config(vec![c.der.clone()], c.key.clone_key()),
            stub_whoami(
                200,
                json!({"principal": "eval:jane", "kind": kind, "expires_at": expires_at}),
            ),
        );
        let (_dir, mut sys) = home();
        let r = lfrg_with(&mut sys, &["setup", &bundle(srv.port, &pin_of(&c), TOK)]);
        assert_eq!(r.code, 0, "{}", r.err());
        let out = r.out();
        assert!(out.contains("signed in as eval:jane (user)"), "{out}");
        assert!(out.contains(want), "{expires_at}: {out}");
    }
}

/// A token the identity provider issued (the server's `token_expires_at`,
/// `expires_at` null) is not "no expiry": setup prints its instant as
/// `lfrg whoami` does for a token file. A pinned config takes its token
/// only from a file, so there is no sign-in to renew it.
#[test]
fn setup_shows_an_identity_provider_tokens_expiry() {
    let c = self_signed(&["127.0.0.1", "localhost"], false);
    let srv = tls_server(
        server_config(vec![c.der.clone()], c.key.clone_key()),
        stub_whoami(
            200,
            json!({"principal": "oidc:alice", "kind": "user", "expires_at": null,
                   "token_expires_at": 1_799_712_300_000u64}),
        ),
    );
    let (_dir, mut sys) = home();
    let r = lfrg_with(&mut sys, &["setup", &bundle(srv.port, &pin_of(&c), TOK)]);
    assert_eq!(r.code, 0, "{}", r.err());
    let out = r.out();
    assert!(
        out.contains("lfrg: signed in as oidc:alice (user), expires 2027-01-12T00:05:00Z\n"),
        "{out}"
    );
}

#[test]
fn setup_writes_0600_and_prints_agent_line() {
    let c = self_signed(&["127.0.0.1", "localhost"], false);
    let srv = tls_server(
        server_config(vec![c.der.clone()], c.key.clone_key()),
        stub(200),
    );
    let (dir, mut sys) = home();
    let r = lfrg_with(&mut sys, &["setup", &bundle(srv.port, &pin_of(&c), TOK)]);
    assert_eq!(r.code, 0, "{}", r.err());
    let out = r.out();
    assert!(
        out.contains("claude mcp add lanternfish -- lfrg mcp"),
        "{out}"
    );
    assert!(out.contains(&colon_hex(&sha256(c.der.as_ref()))), "{out}");
    assert!(
        out.contains(&format!("certificate pinned: {}", pin_of(&c))),
        "{out}"
    );
    assert!(out.contains("signed in as eval:jane"), "{out}");
    assert!(out.contains("expires 2027-01-15T00:00:00Z"), "{out}");
    assert!(!out.contains('\u{1b}'), "server text is escaped: {out:?}");
    assert!(
        out.contains("Never set NODE_TLS_REJECT_UNAUTHORIZED=0"),
        "{out}"
    );
    // R124 A7: the browser's sign-in form takes the same line.
    assert!(
        out.contains("To sign in there, paste the same line your operator sent"),
        "{out}"
    );
    assert_no_token(&r, &[TOK]);

    let d = cfg_dir(dir.path());
    let token = d.join("token");
    let toml_path = d.join("client.toml");
    assert_eq!(mode(&token), 0o600);
    assert_eq!(mode(&toml_path), 0o600);
    assert_eq!(
        std::fs::read_to_string(&token).unwrap(),
        format!(
            "{TOK}\n# lfrg setup: server=https://127.0.0.1:{} pin={}\n",
            srv.port,
            pin_of(&c)
        ),
        "the token file names the server and pin it belongs to (review M1)"
    );
    let text = std::fs::read_to_string(&toml_path).unwrap();
    assert!(!text.contains(TOK));
    let cfg: toml::Table = toml::from_str(&text).unwrap();
    assert_eq!(
        cfg["server"].as_str(),
        Some(format!("https://127.0.0.1:{}", srv.port).as_str())
    );
    assert_eq!(cfg["pin"].as_str(), Some(pin_of(&c).as_str()));
    assert_eq!(cfg["pin_chain"].as_bool(), Some(false));
    assert_eq!(
        cfg["token_file"].as_str(),
        Some(token.display().to_string().as_str())
    );
    assert!(
        cfg.get("ca_file").is_none(),
        "the pinned certificate is never a CA file"
    );

    // The token went to the pinned server, in the header, once.
    let seen = srv.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].line.starts_with("GET /v1/whoami "));
    assert_eq!(
        seen[0].header("authorization"),
        Some(format!("Bearer {TOK}").as_str())
    );

    // The bridge then works through the pin with the saved token.
    let r = mcp(
        &mut sys,
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
    );
    assert_eq!(r.code, 0, "{}", r.err());
    let l = lines(&r);
    assert_eq!(l.len(), 1);
    assert_eq!(l[0]["id"], 1);
    assert_eq!(l[0]["result"]["protocolVersion"], "2025-06-18");
    assert_no_token(&r, &[TOK]);
    let seen = srv.seen.lock().unwrap().clone();
    let post = seen.last().unwrap();
    assert!(post.line.starts_with("POST /mcp "));
    assert_eq!(
        post.header("authorization"),
        Some(format!("Bearer {TOK}").as_str())
    );
    assert_eq!(
        post.header("accept"),
        Some("application/json, text/event-stream")
    );
}

#[test]
fn setup_reads_the_bundle_from_stdin() {
    let c = self_signed(&["127.0.0.1"], false);
    let srv = tls_server(
        server_config(vec![c.der.clone()], c.key.clone_key()),
        stub(200),
    );
    let (dir, mut sys) = home();
    sys.input =
        std::io::Cursor::new(format!("{}\n", bundle(srv.port, &pin_of(&c), TOK)).into_bytes());
    let r = lfrg_with(&mut sys, &["setup", "-"]);
    assert_eq!(r.code, 0, "{}", r.err());
    assert!(cfg_dir(dir.path()).join("token").exists());
    assert_no_token(&r, &[TOK]);
}

#[test]
fn pin_mismatch_is_refused_before_any_token() {
    let c = self_signed(&["127.0.0.1", "localhost"], false);
    let other = self_signed(&["127.0.0.1", "localhost"], false);
    let srv = tls_server(
        server_config(vec![c.der.clone()], c.key.clone_key()),
        stub(200),
    );
    let (dir, mut sys) = home();
    let r = lfrg_with(
        &mut sys,
        &["setup", &bundle(srv.port, &pin_of(&other), TOK)],
    );
    assert_eq!(r.code, 2);
    assert!(
        r.err()
            .contains(&format!("the server presents {}", pin_of(&c))),
        "{}",
        r.err()
    );
    assert!(
        r.err()
            .contains(&format!("the bundle pins {}", pin_of(&other))),
        "{}",
        r.err()
    );
    assert!(
        srv.seen.lock().unwrap().is_empty(),
        "no request, so no token, reached the server"
    );
    assert!(r.requests.is_empty());
    nothing_written(dir.path());
    assert_no_token(&r, &[TOK]);
}

#[test]
fn pinned_ca_certificate_is_refused() {
    let c = self_signed(&["127.0.0.1", "localhost"], true);
    let srv = tls_server(
        server_config(vec![c.der.clone()], c.key.clone_key()),
        stub(200),
    );
    let (dir, mut sys) = home();
    let r = lfrg_with(&mut sys, &["setup", &bundle(srv.port, &pin_of(&c), TOK)]);
    assert_eq!(r.code, 2);
    assert!(r.err().contains("CA:TRUE"), "{}", r.err());
    assert!(srv.seen.lock().unwrap().is_empty());
    nothing_written(dir.path());
    assert_no_token(&r, &[TOK]);
}

#[test]
fn self_signed_pin_refuses_foreign_dns_san() {
    let c = self_signed(&["127.0.0.1", "localhost", "api.example.test"], false);
    let srv = tls_server(
        server_config(vec![c.der.clone()], c.key.clone_key()),
        stub(200),
    );
    let (dir, mut sys) = home();
    let r = lfrg_with(&mut sys, &["setup", &bundle(srv.port, &pin_of(&c), TOK)]);
    assert_eq!(r.code, 2);
    assert!(
        r.err().contains("also names api.example.test"),
        "{}",
        r.err()
    );
    assert!(r.err().contains("--ca-file"), "{}", r.err());
    assert!(srv.seen.lock().unwrap().is_empty());
    nothing_written(dir.path());
}

#[test]
fn self_signed_pin_must_name_the_bundle_host() {
    let c = self_signed(&["localhost"], false);
    let srv = tls_server(
        server_config(vec![c.der.clone()], c.key.clone_key()),
        stub(200),
    );
    let (dir, mut sys) = home();
    let r = lfrg_with(&mut sys, &["setup", &bundle(srv.port, &pin_of(&c), TOK)]);
    assert_eq!(r.code, 2);
    assert!(r.err().contains("not issued for 127.0.0.1"), "{}", r.err());
    nothing_written(dir.path());
}

#[test]
fn chain_mode_accepts_extra_sans_with_ca_file() {
    let (ca, leaf) = ca_and_leaf(&["127.0.0.1", "other.example.test"]);
    let srv = tls_server(
        server_config(vec![leaf.der.clone(), ca.der.clone()], leaf.key.clone_key()),
        stub(200),
    );
    // Without the team CA: a self-signed pin, and the extra name refused.
    let (dir, mut sys) = home();
    let r = lfrg_with(&mut sys, &["setup", &bundle(srv.port, &pin_of(&leaf), TOK)]);
    assert_eq!(r.code, 2);
    assert!(
        r.err().contains("also names other.example.test"),
        "{}",
        r.err()
    );
    assert!(r.err().contains("--ca-file"), "{}", r.err());
    nothing_written(dir.path());

    // With it: chain mode.
    let ca_path = dir.path().join("team-ca.pem");
    std::fs::write(&ca_path, &ca.pem).unwrap();
    let r = lfrg_with(
        &mut sys,
        &[
            "setup",
            "--ca-file",
            ca_path.to_str().unwrap(),
            &bundle(srv.port, &pin_of(&leaf), TOK),
        ],
    );
    assert_eq!(r.code, 0, "{}", r.err());
    assert!(r.out().contains("its chain is verified too"), "{}", r.out());
    assert!(
        r.out().contains("there should be no warning"),
        "{}",
        r.out()
    );
    let cfg: toml::Table =
        toml::from_str(&std::fs::read_to_string(cfg_dir(dir.path()).join("client.toml")).unwrap())
            .unwrap();
    assert_eq!(cfg["pin_chain"].as_bool(), Some(true));
    assert_eq!(
        cfg["ca_file"].as_str(),
        Some(
            std::fs::canonicalize(&ca_path)
                .unwrap()
                .display()
                .to_string()
                .as_str()
        )
    );
    assert_eq!(cfg["pin"].as_str(), Some(pin_of(&leaf).as_str()));
}

#[test]
fn setup_saves_nothing_when_whoami_refuses() {
    let c = self_signed(&["127.0.0.1"], false);
    let srv = tls_server(
        server_config(vec![c.der.clone()], c.key.clone_key()),
        stub(401),
    );
    let (dir, mut sys) = home();
    let r = lfrg_with(&mut sys, &["setup", &bundle(srv.port, &pin_of(&c), TOK)]);
    assert_eq!(r.code, 2);
    assert!(r.err().contains("refused the token"), "{}", r.err());
    nothing_written(dir.path());
    assert_no_token(&r, &[TOK]);
}

/// R128: a server that refuses the bundle's name answers `/v1/whoami`
/// with `403 forbidden_host`. That is the operator's allowlist, not the
/// token: setup says so, names `serve.allowed_hosts`, and saves nothing.
#[test]
fn setup_reports_a_host_refusal_as_the_allowlist() {
    let c = self_signed(&["127.0.0.1"], false);
    let handler: Arc<Handler> = Arc::new(|r: &Req| {
        if r.line.starts_with("GET /v1/whoami ") {
            return (403, r#"{"error":{"code":"forbidden_host"}}"#.into());
        }
        (404, "{}".into())
    });
    let srv = tls_server(
        server_config(vec![c.der.clone()], c.key.clone_key()),
        handler,
    );
    let (dir, mut sys) = home();
    let r = lfrg_with(&mut sys, &["setup", &bundle(srv.port, &pin_of(&c), TOK)]);
    assert_eq!(r.code, 2);
    let err = r.err();
    assert!(err.contains("serve.allowed_hosts"), "{err}");
    assert!(err.contains("127.0.0.1"), "{err}");
    assert!(!err.contains("revoked"), "{err}");
    assert!(!err.contains("refused the token"), "{err}");
    nothing_written(dir.path());
    assert_no_token(&r, &[TOK]);
}

#[test]
fn setup_without_whoami_saves_and_says_unchecked() {
    let c = self_signed(&["127.0.0.1"], false);
    let srv = tls_server(
        server_config(vec![c.der.clone()], c.key.clone_key()),
        stub(404),
    );
    let (dir, mut sys) = home();
    let r = lfrg_with(&mut sys, &["setup", &bundle(srv.port, &pin_of(&c), TOK)]);
    assert_eq!(r.code, 0, "{}", r.err());
    assert!(r.out().contains("the token was not checked"), "{}", r.out());
    assert!(cfg_dir(dir.path()).join("token").exists());
}

#[test]
fn setup_refuses_other_server_without_replace() {
    let c = self_signed(&["127.0.0.1"], false);
    let srv = tls_server(
        server_config(vec![c.der.clone()], c.key.clone_key()),
        stub(200),
    );
    let (dir, mut sys) = home();
    let d = cfg_dir(dir.path());
    std::fs::create_dir_all(&d).unwrap();
    let old = "server = \"https://old.example.test\"\n";
    std::fs::write(d.join("client.toml"), old).unwrap();
    std::fs::set_permissions(
        d.join("client.toml"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let b = bundle(srv.port, &pin_of(&c), TOK);
    let r = lfrg_with(&mut sys, &["setup", &b]);
    assert_eq!(r.code, 2);
    assert!(r.err().contains("--replace"), "{}", r.err());
    assert!(srv.seen.lock().unwrap().is_empty());
    assert_eq!(std::fs::read_to_string(d.join("client.toml")).unwrap(), old);
    assert!(!d.join("token").exists());
    let r = lfrg_with(&mut sys, &["setup", "--replace", &b]);
    assert_eq!(r.code, 0, "{}", r.err());
}

#[test]
fn setup_usage_errors_never_echo_the_bundle() {
    let (_dir, mut sys) = home();
    let b = bundle(1, &fingerprint(&[7; 32]), TOK);
    let r = lfrg_with(&mut sys, &["setup", &b, "extra"]);
    assert_eq!(r.code, 2);
    assert!(r.err().contains("usage: lfrg setup"), "{}", r.err());
    assert_no_token(&r, &[TOK]);
    let r = lfrg_with(&mut sys, &["setup", &b[..b.len() - 3]]);
    assert_eq!(r.code, 2);
    assert!(r.err().contains("token"), "{}", r.err());
    assert_no_token(&r, &[&TOK[..TOK.len() - 3]]);
}

#[test]
fn repin_changes_only_the_pin() {
    let c1 = self_signed(&["127.0.0.1", "localhost"], false);
    let c2 = self_signed(&["127.0.0.1", "localhost"], false);
    let srv = tls_server(
        server_config(vec![c1.der.clone()], c1.key.clone_key()),
        stub(200),
    );
    let (dir, mut sys) = home();
    let r = lfrg_with(&mut sys, &["setup", &bundle(srv.port, &pin_of(&c1), TOK)]);
    assert_eq!(r.code, 0, "{}", r.err());
    let d = cfg_dir(dir.path());
    let before = std::fs::read_to_string(d.join("client.toml")).unwrap();

    // The operator renews the certificate: the bridge refuses it, and
    // says to re-pin.
    *srv.config.lock().unwrap() = server_config(vec![c2.der.clone()], c2.key.clone_key());
    let r = mcp(
        &mut sys,
        "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/list\"}\n",
    );
    let l = lines(&r);
    assert_eq!(l[0]["id"], 3);
    assert_eq!(l[0]["error"]["code"], code::UNREACHABLE);
    assert!(
        l[0]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--repin"),
        "{l:?}"
    );
    // Review L2: a running bridge keeps its start-time pin, so the
    // message says to restart the agent after re-pinning.
    assert!(
        l[0]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("restart your agent"),
        "{l:?}"
    );

    let r = lfrg_with(&mut sys, &["setup", "--repin", &pin_of(&c2)]);
    assert_eq!(r.code, 0, "{}", r.err());
    assert_no_token(&r, &[TOK]);
    assert_eq!(
        std::fs::read_to_string(d.join("token")).unwrap(),
        format!(
            "{TOK}\n# lfrg setup: server=https://127.0.0.1:{} pin={}\n",
            srv.port,
            pin_of(&c2)
        ),
        "the token is kept; its binding follows the new pin"
    );
    let after = std::fs::read_to_string(d.join("client.toml")).unwrap();
    assert_eq!(after, before.replace(&pin_of(&c1), &pin_of(&c2)));
    let r = mcp(
        &mut sys,
        "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/list\"}\n",
    );
    assert_eq!(lines(&r)[0]["id"], 4);
    assert!(lines(&r)[0].get("result").is_some(), "{}", r.out());
}

/// `text_only` is the user's choice, not the server's: a new line from the
/// operator and a new pin both keep it.
#[test]
fn setup_and_repin_keep_text_only() {
    let c = self_signed(&["127.0.0.1", "localhost"], false);
    let srv = tls_server(
        server_config(vec![c.der.clone()], c.key.clone_key()),
        stub(200),
    );
    let (dir, mut sys) = home();
    let line = bundle(srv.port, &pin_of(&c), TOK);
    let pin = pin_of(&c);
    let toml = cfg_dir(dir.path()).join("client.toml");
    let read = || std::fs::read_to_string(&toml).unwrap();
    assert_eq!(lfrg_with(&mut sys, &["setup", &line]).code, 0);
    assert!(!read().contains("text_only"), "{}", read());
    for value in [true, false] {
        let set = format!("text_only = {value}\n");
        for again in [
            ["setup", line.as_str()].as_slice(),
            &["setup", "--repin", &pin],
        ] {
            let without: String = read()
                .lines()
                .filter(|l| !l.starts_with("text_only"))
                .map(|l| format!("{l}\n"))
                .collect();
            std::fs::write(&toml, without + &set).unwrap();
            let r = lfrg_with(&mut sys, again);
            assert_eq!(r.code, 0, "{}", r.err());
            assert!(read().contains(&set), "{}: {}", again[1], read());
        }
    }
}

#[test]
fn login_refuses_a_pinned_config() {
    let (dir, mut sys) = home();
    let d = cfg_dir(dir.path());
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(
        d.join("client.toml"),
        format!(
            "server = \"https://h.example.test\"\npin = \"{}\"\n",
            fingerprint(&[1; 32])
        ),
    )
    .unwrap();
    std::fs::set_permissions(
        d.join("client.toml"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let r = lfrg_with(&mut sys, &["login", "--client-id", "x"]);
    assert_eq!(r.code, 2);
    assert!(r.err().contains("lfrg setup"), "{}", r.err());
    assert!(r.requests.is_empty());
}

/// A pinned `client.toml` is written by `lfrg setup` (a team server) and
/// by a lanternfish quick start's `up`, which also saves the token: the
/// refusal is true for both, says there is nothing to sign in to, and
/// does not send a quick start's user to an operator they do not have.
#[test]
fn login_with_a_pinned_config_says_the_token_is_saved() {
    let (dir, mut sys) = home();
    let d = cfg_dir(dir.path());
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(
        d.join("client.toml"),
        format!(
            "server = \"https://127.0.0.1:18765\"\ntoken_file = \"{}\"\npin = \"{}\"\n",
            d.join("quickstart-demo.token").display(),
            fingerprint(&[1; 32])
        ),
    )
    .unwrap();
    std::fs::set_permissions(
        d.join("client.toml"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    for args in [&["login"][..], &["login", "--client-id", "x"]] {
        let r = lfrg_with(&mut sys, args);
        assert_eq!(r.code, 2, "{args:?}");
        let e = r.err();
        assert!(e.contains("nothing to sign in to"), "{args:?}: {e}");
        assert!(e.contains("already saved"), "{args:?}: {e}");
        assert!(e.contains("lfrg whoami"), "{args:?}: {e}");
        assert!(e.contains("quick start"), "{args:?}: {e}");
        assert!(e.contains("lfrg setup"), "{args:?}: {e}");
        assert!(!e.contains("enrolled tokens, not sign-in"), "{args:?}: {e}");
        assert_eq!(e.trim_end().lines().count(), 1, "{args:?}: {e}");
        assert!(r.requests.is_empty(), "{args:?}");
    }
}

// ------------------------------------------------------------ the pin itself

fn pinned(host: &str, port: u16, c: &Cert) -> HttpTransport {
    HttpTransport::with_tls(&Tls {
        ca_pem: None,
        pin: Some(Pin {
            host: host.into(),
            port,
            sha256: sha256(c.der.as_ref()),
            chain: false,
        }),
    })
    .unwrap()
}

fn get(t: &HttpTransport, url: &str) -> Result<Reply, TransportError> {
    t.request("GET", url, &[], None)
}

#[test]
fn pinned_transport_accepts_only_the_pinned_cert() {
    let a = self_signed(&["127.0.0.1", "localhost"], false);
    let b = self_signed(&["127.0.0.1", "localhost"], false);
    let sa = tls_server(
        server_config(vec![a.der.clone()], a.key.clone_key()),
        stub(200),
    );
    let sb = tls_server(
        server_config(vec![b.der.clone()], b.key.clone_key()),
        stub(200),
    );
    let ok = get(
        &pinned("127.0.0.1", sa.port, &a),
        &format!("https://127.0.0.1:{}/v1/whoami", sa.port),
    );
    assert_eq!(ok.unwrap().status, 200);
    let e = get(
        &pinned("127.0.0.1", sb.port, &a),
        &format!("https://127.0.0.1:{}/v1/whoami", sb.port),
    )
    .unwrap_err()
    .to_string();
    assert!(
        e.contains(&format!(
            "its certificate {} is not the pinned {}",
            pin_of(&b),
            pin_of(&a)
        )),
        "{e}"
    );
    assert!(sb.seen.lock().unwrap().is_empty());
}

/// Design decision (2026-12-11): the pin is consulted for its own
/// host and port only. The same certificate, valid for the name, is
/// refused on any other origin, where ordinary verification applies.
#[test]
fn pin_is_consulted_only_for_its_own_origin() {
    let a = self_signed(&["127.0.0.1", "localhost"], false);
    let s = tls_server(
        server_config(vec![a.der.clone()], a.key.clone_key()),
        stub(200),
    );
    let url = format!("https://127.0.0.1:{}/v1/whoami", s.port);
    // Control: pinned for this origin, accepted.
    assert_eq!(
        get(&pinned("127.0.0.1", s.port, &a), &url).unwrap().status,
        200
    );
    // Pinned for another name on the same port: 127.0.0.1 is not it.
    assert!(get(&pinned("localhost", s.port, &a), &url).is_err());
    // Pinned for the same name on another port.
    assert!(
        get(
            &pinned("127.0.0.1", s.port.wrapping_add(1).max(1), &a),
            &url
        )
        .is_err()
    );
    assert_eq!(
        s.seen.lock().unwrap().len(),
        1,
        "only the control's request was answered"
    );
}

#[test]
fn pinned_cert_with_the_wrong_key_is_refused() {
    let a = self_signed(&["127.0.0.1"], false);
    let other = self_signed(&["127.0.0.1"], false);
    let s = tls_server(wrong_key_config(&a, &other), stub(200));
    let e = get(
        &pinned("127.0.0.1", s.port, &a),
        &format!("https://127.0.0.1:{}/", s.port),
    );
    assert!(
        e.is_err(),
        "a server without the pinned certificate's key must fail the handshake"
    );
    assert!(s.seen.lock().unwrap().is_empty());
}

// ------------------------------------------------------------ the bridge

const SEARCH_SPEC: &[(&str, &[u8])] = &[("src/a.go", b"func Needle() {}\n")];

fn real_server() -> String {
    use std::sync::OnceLock;
    static S: OnceLock<String> = OnceLock::new();
    S.get_or_init(|| {
        let dir = tmp();
        let spec: Vec<RepoSpec> = vec![(
            "h/acme/alpha",
            "main",
            vec![(
                "main",
                SEARCH_SPEC.iter().map(|(p, b)| (*p, b.to_vec())).collect(),
            )],
        )];
        let m = make_corpus(&dir.path().join("a"), &spec);
        let snap = build_index(&m, &dir.path().join("idx"));
        let vis = visibility(json!({"principals": {"alice": ["h/acme/*"], "bob": []}}));
        let url = serve(core(&snap, vis), Default::default());
        till_exit(dir);
        url
    })
    .clone()
}

fn bridge_sys(token: &str) -> Mem {
    let mut sys = Mem::default();
    sys.env.insert("LANTERNFISH_SERVER".into(), real_server());
    sys.env.insert("LANTERNFISH_TOKEN".into(), token.into());
    sys
}

const INIT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#;
const INITIALIZED: &str = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;

#[test]
fn mcp_bridge_round_trip() {
    let mut sys = bridge_sys(ALICE);
    let input = [
        INIT,
        INITIALIZED,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        r#"{"jsonrpc":"2.0","id":"three","method":"tools/call","params":{"name":"search_code","arguments":{"query":"Needle"}}}"#,
        "",
        "not json",
    ]
    .join("\n");
    let r = mcp(&mut sys, &format!("{input}\n"));
    assert_eq!(r.code, 0, "{}", r.err());
    let l = lines(&r);
    assert_eq!(l.len(), 4, "{}", r.out());
    assert_eq!(l[0]["id"], 1);
    assert!(l[0]["result"]["protocolVersion"].is_string(), "{}", l[0]);
    assert_eq!(l[1]["id"], 2);
    let tools = l[1]["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["name"] == "search_code"));
    assert_eq!(l[2]["id"], "three");
    assert!(
        l[2]["result"].to_string().contains("h/acme/alpha"),
        "{}",
        l[2]
    );
    assert_eq!(l[3]["id"], Value::Null);
    assert_eq!(l[3]["error"]["code"], code::PARSE);
    // One POST per message (the blank line and the bad one send nothing).
    assert_eq!(r.requests.len(), 4);
    assert!(
        r.requests
            .iter()
            .all(|(m, u, _)| m == "POST" && u.ends_with("/mcp"))
    );
    assert_no_token(&r, &[ALICE]);
}

#[test]
fn mcp_bad_token_errors_carry_the_id() {
    let bad = "tok-nobody-0123456789";
    let mut sys = bridge_sys(bad);
    let r = mcp(
        &mut sys,
        &format!(
            "{INIT}\n{INITIALIZED}\n{{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"tools/list\"}}\n"
        ),
    );
    assert_eq!(r.code, 0);
    let l = lines(&r);
    assert_eq!(l.len(), 2, "no line for the notification: {}", r.out());
    assert_eq!(l[0]["id"], 1);
    assert_eq!(l[0]["error"]["code"], code::UNAUTHORIZED);
    assert_eq!(l[1]["id"], 9);
    assert!(r.err().contains("refused the token (401)"), "{}", r.err());
    assert_no_token(&r, &[bad]);
}

#[test]
fn mcp_without_a_token_exits_2() {
    let mut sys = Mem::default();
    sys.env
        .insert("LANTERNFISH_SERVER".into(), "https://h.example.test".into());
    let r = mcp(&mut sys, &format!("{INIT}\n"));
    assert_eq!(r.code, 2);
    assert!(r.out().is_empty());
    assert!(r.err().contains("no token"), "{}", r.err());
    assert!(r.requests.is_empty());
}

/// A scripted `/mcp`: answers by the bearer token, records headers, and
/// may run a side effect on the first request.
#[derive(Debug)]
struct McpFake {
    good: String,
    headers: Mutex<Vec<Vec<(String, String)>>>,
    on_first: Mutex<Option<(std::path::PathBuf, String)>>,
}

impl Transport for McpFake {
    fn request(
        &self,
        _m: &str,
        _u: &str,
        headers: &[(&str, String)],
        body: Option<&[u8]>,
    ) -> Result<Reply, TransportError> {
        self.headers.lock().unwrap().push(
            headers
                .iter()
                .map(|(a, b)| (a.to_string(), b.clone()))
                .collect(),
        );
        if let Some((p, t)) = self.on_first.lock().unwrap().take() {
            std::fs::write(p, t).unwrap();
        }
        let auth = headers
            .iter()
            .find(|(n, _)| *n == "authorization")
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        if auth != format!("Bearer {}", self.good) {
            return Ok(Reply {
                status: 401,
                headers: vec![],
                body: br#"{"error":{"code":"unauthorized"}}"#.to_vec(),
            });
        }
        let v: Value = serde_json::from_slice(body.unwrap_or(b"null")).unwrap_or(Value::Null);
        if v.get("id").is_none() {
            return Ok(Reply {
                status: 202,
                headers: vec![],
                body: vec![],
            });
        }
        Ok(Reply {
            status: 200,
            headers: vec![("content-type".into(), "application/json".into())],
            body: json!({"jsonrpc":"2.0","id":v["id"],"result":{"protocolVersion":"2025-03-26","x":"a\nb"}})
                .to_string()
                .into_bytes(),
        })
    }
}

fn fake(good: &str) -> Arc<McpFake> {
    Arc::new(McpFake {
        good: good.into(),
        headers: Mutex::new(vec![]),
        on_first: Mutex::new(None),
    })
}

#[test]
fn mcp_rereads_token_file_on_401() {
    let dir = tmp();
    let f = dir.path().join("tok");
    std::fs::write(&f, format!("{TOK}\n")).unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
    let fk = fake(TOK2);
    // The member re-ran `lfrg setup` after `rotate` while the agent ran.
    *fk.on_first.lock().unwrap() = Some((f.clone(), format!("{TOK2}\n")));
    let mut sys = Mem {
        fake: Some(fk.clone()),
        ..Mem::default()
    };
    sys.env
        .insert("LANTERNFISH_SERVER".into(), "https://h.example.test".into());
    sys.env
        .insert("LANTERNFISH_TOKEN_FILE".into(), f.display().to_string());
    let r = mcp(
        &mut sys,
        "{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"tools/list\"}\n",
    );
    let l = lines(&r);
    assert_eq!(l.len(), 1);
    assert_eq!(l[0]["id"], 5);
    assert!(l[0].get("result").is_some(), "{}", r.out());
    assert_eq!(fk.headers.lock().unwrap().len(), 2, "one retry, no loop");
    assert_no_token(&r, &[TOK, TOK2]);

    // A second 401 is not retried again.
    let fk = fake("never");
    let mut sys = Mem {
        fake: Some(fk.clone()),
        ..Mem::default()
    };
    sys.env
        .insert("LANTERNFISH_SERVER".into(), "https://h.example.test".into());
    sys.env
        .insert("LANTERNFISH_TOKEN_FILE".into(), f.display().to_string());
    let r = mcp(
        &mut sys,
        "{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"tools/list\"}\n",
    );
    assert_eq!(lines(&r)[0]["error"]["code"], code::UNAUTHORIZED);
    assert_eq!(
        fk.headers.lock().unwrap().len(),
        1,
        "same token re-read: no retry"
    );
}

/// `lfrg mcp` with no flags and no token variables takes `server` and
/// `token_file` from client.toml and sends that file's token; a missing or
/// unreadable file is an error, and nothing is sent without a token.
#[test]
fn mcp_reads_server_and_token_file_from_client_toml() {
    let dir = tmp();
    let cfg = dir.path().join("config/lanternfish");
    std::fs::create_dir_all(&cfg).unwrap();
    let f = cfg.join("quickstart.token");
    std::fs::write(&f, format!("{TOK}\n")).unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(
        cfg.join("client.toml"),
        format!(
            "server = \"https://h.example.test\"\ntoken_file = \"{}\"\n",
            f.display()
        ),
    )
    .unwrap();
    let new_sys = |fk: &Arc<McpFake>| {
        let mut sys = Mem {
            fake: Some(fk.clone()),
            ..Mem::default()
        };
        sys.env.insert(
            "XDG_CONFIG_HOME".into(),
            config_home(dir.path()).display().to_string(),
        );
        sys
    };
    let call = r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"search_code","arguments":{"query":"x"}}}"#;

    let fk = fake(TOK);
    let mut sys = new_sys(&fk);
    assert!(sys.env.keys().all(|k| !k.starts_with("LANTERNFISH_")));
    let r = mcp(&mut sys, &format!("{call}\n"));
    assert_eq!(r.code, 0, "{}", r.err());
    let l = lines(&r);
    assert_eq!(l.len(), 1, "{}", r.out());
    assert!(l[0].get("result").is_some(), "{}", r.out());
    {
        let h = fk.headers.lock().unwrap();
        assert_eq!(h.len(), 1);
        let auth: Vec<_> = h[0].iter().filter(|(n, _)| n == "authorization").collect();
        assert_eq!(auth.len(), 1);
        assert_eq!(auth[0].1, format!("Bearer {TOK}"));
    }
    assert!(
        r.requests
            .iter()
            .all(|(_, u, _)| u == "https://h.example.test/mcp")
    );
    assert_no_token(&r, &[TOK]);

    // Missing, then unreadable: an error that names the file, no request.
    for unreadable in [false, true] {
        if unreadable {
            std::fs::write(&f, format!("{TOK}\n")).unwrap();
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o000)).unwrap();
        } else {
            std::fs::remove_file(&f).unwrap();
        }
        let fk = fake(TOK);
        let mut sys = new_sys(&fk);
        let r = mcp(&mut sys, &format!("{call}\n"));
        assert_eq!(r.code, 2, "unreadable={unreadable}: {}", r.err());
        assert!(r.out().is_empty(), "{}", r.out());
        assert!(r.err().contains("quickstart.token"), "{}", r.err());
        assert!(fk.headers.lock().unwrap().is_empty(), "nothing was sent");
        assert_no_token(&r, &[TOK]);
    }
}

#[test]
fn mcp_sends_protocol_version_after_initialize() {
    let fk = fake("t");
    let mut sys = Mem {
        fake: Some(fk.clone()),
        ..Mem::default()
    };
    sys.env
        .insert("LANTERNFISH_SERVER".into(), "https://h.example.test".into());
    sys.env.insert("LANTERNFISH_TOKEN".into(), "t".into());
    let r = mcp(
        &mut sys,
        &format!("{INIT}\n{INITIALIZED}\n{{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}}\n"),
    );
    let l = lines(&r);
    assert_eq!(l.len(), 2, "202 gives no line: {}", r.out());
    assert_eq!(
        l[0]["result"]["x"], "a\nb",
        "one line per message, newlines escaped"
    );
    let h = fk.headers.lock().unwrap();
    let pv = |i: usize| {
        h[i].iter()
            .find(|(n, _)| n == "mcp-protocol-version")
            .map(|(_, v)| v.clone())
    };
    assert_eq!(pv(0), None);
    assert_eq!(pv(1).as_deref(), Some("2025-03-26"));
    assert_eq!(pv(2).as_deref(), Some("2025-03-26"));
}

#[test]
fn mcp_parse_error_and_oversized_line() {
    let fk = fake("t");
    let mut sys = Mem {
        fake: Some(fk.clone()),
        ..Mem::default()
    };
    sys.env
        .insert("LANTERNFISH_SERVER".into(), "https://h.example.test".into());
    sys.env.insert("LANTERNFISH_TOKEN".into(), "t".into());
    let big = "x".repeat(lanternfish_client::mcp::MAX_LINE + 1);
    let r = mcp(
        &mut sys,
        &format!("[1,\n{big}\n{{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"ping\"}}"),
    );
    let l = lines(&r);
    assert_eq!(l.len(), 3, "{}", r.err());
    assert_eq!(l[0]["error"]["code"], code::PARSE);
    assert_eq!(l[1]["error"]["code"], code::INVALID_REQUEST);
    assert_eq!(l[1]["id"], Value::Null);
    assert_eq!(
        l[2]["id"], 7,
        "the bridge keeps going; a last line without newline counts"
    );
    assert_eq!(fk.headers.lock().unwrap().len(), 1);
}

// ------------------------------------------------------------ review round 1

/// Runs a hook on the first request, then answers 401; records every
/// `Authorization` header.
struct HookFake {
    hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    auths: Mutex<Vec<String>>,
}

impl std::fmt::Debug for HookFake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HookFake")
    }
}

impl Transport for HookFake {
    fn request(
        &self,
        _m: &str,
        _u: &str,
        headers: &[(&str, String)],
        _body: Option<&[u8]>,
    ) -> Result<Reply, TransportError> {
        for (n, v) in headers {
            if *n == "authorization" {
                self.auths.lock().unwrap().push(v.clone());
            }
        }
        let hook = self.hook.lock().unwrap().take();
        if let Some(h) = hook {
            h();
        }
        Ok(Reply {
            status: 401,
            headers: vec![],
            body: br#"{"error":{"code":"unauthorized"}}"#.to_vec(),
        })
    }
}

fn hook_fake(hook: Option<Box<dyn FnOnce() + Send>>) -> Arc<HookFake> {
    Arc::new(HookFake {
        hook: Mutex::new(hook),
        auths: Mutex::new(vec![]),
    })
}

/// Review M1, the bridge route: a bridge running against A; the member
/// runs `setup --replace` for B; A answers 401. B's token must never
/// reach A: the bridge sees that client.toml changed and says to restart.
#[test]
fn mcp_does_not_send_a_replaced_servers_token() {
    let a = self_signed(&["127.0.0.1"], false);
    let b = self_signed(&["127.0.0.1"], false);
    let sa = tls_server(
        server_config(vec![a.der.clone()], a.key.clone_key()),
        stub(200),
    );
    let sb = tls_server(
        server_config(vec![b.der.clone()], b.key.clone_key()),
        stub(200),
    );
    let (_dir, mut sys) = home();
    let r = lfrg_with(&mut sys, &["setup", &bundle(sa.port, &pin_of(&a), TOK)]);
    assert_eq!(r.code, 0, "{}", r.err());

    let env = sys.env.clone();
    let line_b = bundle(sb.port, &pin_of(&b), TOK2);
    let fk = hook_fake(Some(Box::new(move || {
        let mut s2 = Mem {
            env,
            ..Mem::default()
        };
        let r = lfrg_with(&mut s2, &["setup", "--replace", &line_b]);
        assert_eq!(r.code, 0, "{}", r.err());
    })));
    sys.fake = Some(fk.clone());
    let r = mcp(
        &mut sys,
        "{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"tools/list\"}\n",
    );
    let auths = fk.auths.lock().unwrap().clone();
    assert!(
        auths.iter().all(|h| !h.contains(TOK2)),
        "B's token was sent to A"
    );
    assert_eq!(auths, vec![format!("Bearer {TOK}")], "no retry");
    let l = lines(&r);
    assert_eq!(l.len(), 1);
    assert_eq!(l[0]["id"], 7);
    assert_eq!(l[0]["error"]["code"], code::UNAUTHORIZED);
    assert!(
        l[0]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("restart your agent"),
        "{l:?}"
    );
    assert_no_token(&r, &[TOK, TOK2]);
}

/// Review M1, the write-order route: B's token file is in place but
/// client.toml still names and pins A (its write failed). No lfrg run
/// may send B's token to A.
#[test]
fn token_written_without_its_config_is_refused() {
    let a = self_signed(&["127.0.0.1"], false);
    let b = self_signed(&["127.0.0.1"], false);
    let sa = tls_server(
        server_config(vec![a.der.clone()], a.key.clone_key()),
        stub(200),
    );
    let sb = tls_server(
        server_config(vec![b.der.clone()], b.key.clone_key()),
        stub(200),
    );
    let (dir_a, mut sys_a) = home();
    let r = lfrg_with(&mut sys_a, &["setup", &bundle(sa.port, &pin_of(&a), TOK)]);
    assert_eq!(r.code, 0, "{}", r.err());
    let (dir_b, mut sys_b) = home();
    let r = lfrg_with(&mut sys_b, &["setup", &bundle(sb.port, &pin_of(&b), TOK2)]);
    assert_eq!(r.code, 0, "{}", r.err());
    // What `setup --replace B` leaves when only the token's rename landed.
    std::fs::write(
        cfg_dir(dir_a.path()).join("token"),
        std::fs::read(cfg_dir(dir_b.path()).join("token")).unwrap(),
    )
    .unwrap();

    let fk = hook_fake(None);
    sys_a.fake = Some(fk.clone());
    let r = mcp(
        &mut sys_a,
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n",
    );
    assert!(fk.auths.lock().unwrap().is_empty(), "a token was sent");
    assert_eq!(r.code, 2);
    assert!(r.err().contains("set up for"), "{}", r.err());
    let r = lfrg_with(&mut sys_a, &["needle"]);
    assert!(fk.auths.lock().unwrap().is_empty(), "a search sent a token");
    assert_eq!(r.code, 2);
    assert_no_token(&r, &[TOK, TOK2]);
}

/// Review L5: temporary files a killed setup left behind are removed.
#[test]
fn setup_sweeps_stale_temp_files() {
    let c = self_signed(&["127.0.0.1"], false);
    let srv = tls_server(
        server_config(vec![c.der.clone()], c.key.clone_key()),
        stub(200),
    );
    let (dir, mut sys) = home();
    let d = cfg_dir(dir.path());
    std::fs::create_dir_all(&d).unwrap();
    std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
    for n in [".token.99999", ".client.toml.99998"] {
        std::fs::write(d.join(n), "stale").unwrap();
    }
    std::fs::write(d.join(".token.notapid"), "kept").unwrap();
    let r = lfrg_with(&mut sys, &["setup", &bundle(srv.port, &pin_of(&c), TOK)]);
    assert_eq!(r.code, 0, "{}", r.err());
    assert!(!d.join(".token.99999").exists());
    assert!(!d.join(".client.toml.99998").exists());
    assert!(d.join(".token.notapid").exists(), "only lfrg's own names");
}

/// Review L3: webpki's leaf rules other than CA:TRUE, pinned against a
/// future webpki that checks the issuer first.
#[test]
fn expired_future_and_client_only_pins_are_refused() {
    let cases: Vec<(Cert, &str)> = vec![
        (
            self_signed_with(&["127.0.0.1"], |p| {
                p.not_before = rcgen::date_time_ymd(2020, 1, 1);
                p.not_after = rcgen::date_time_ymd(2021, 1, 1);
            }),
            "has expired",
        ),
        (
            self_signed_with(&["127.0.0.1"], |p| {
                p.not_before = rcgen::date_time_ymd(2090, 1, 1);
                p.not_after = rcgen::date_time_ymd(2091, 1, 1);
            }),
            "not valid yet",
        ),
        (
            self_signed_with(&["127.0.0.1"], |p| {
                p.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
            }),
            "the certificate is refused",
        ),
    ];
    for (c, want) in cases {
        let srv = tls_server(
            server_config(vec![c.der.clone()], c.key.clone_key()),
            stub(200),
        );
        let (dir, mut sys) = home();
        let r = lfrg_with(&mut sys, &["setup", &bundle(srv.port, &pin_of(&c), TOK)]);
        assert_eq!(r.code, 2, "{want}: {}", r.out());
        assert!(r.err().contains(want), "{want}: {}", r.err());
        assert!(
            srv.seen.lock().unwrap().is_empty(),
            "{want}: the token was sent"
        );
        nothing_written(dir.path());
    }
}

/// Scripted 200 answers, in order.
#[derive(Debug)]
struct Answers(Mutex<Vec<Reply>>);

impl Transport for Answers {
    fn request(
        &self,
        _m: &str,
        _u: &str,
        _h: &[(&str, String)],
        _b: Option<&[u8]>,
    ) -> Result<Reply, TransportError> {
        Ok(self.0.lock().unwrap().remove(0))
    }
}

fn ok200(ctype: &str, body: &str) -> Reply {
    Reply {
        status: 200,
        headers: vec![("content-type".into(), ctype.into())],
        body: body.as_bytes().to_vec(),
    }
}

/// Review L1: a 200 must answer the request it was sent for.
#[test]
fn mcp_200_must_answer_the_request() {
    let json = "application/json";
    let sse = "text/event-stream";
    let fk = Arc::new(Answers(Mutex::new(vec![
        ok200(json, "{}"),
        ok200(json, r#"{"jsonrpc":"2.0","id":99,"result":{}}"#),
        ok200(json, r#""x""#),
        ok200(sse, ""),
        ok200(
            sse,
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{}}\n\ndata: {\"jsonrpc\":\"2.0\",\"id\":5,\"result\":{\"ok\":true}}\n\n",
        ),
    ])));
    let mut sys = Mem {
        fake: Some(fk),
        ..Mem::default()
    };
    sys.env
        .insert("LANTERNFISH_SERVER".into(), "https://h.example.test".into());
    sys.env.insert("LANTERNFISH_TOKEN".into(), "t".into());
    let input: String = (1..=5)
        .map(|i| format!("{{\"jsonrpc\":\"2.0\",\"id\":{i},\"method\":\"ping\"}}\n"))
        .collect();
    let r = mcp(&mut sys, &input);
    let l = lines(&r);
    assert_eq!(l.len(), 6, "{}", r.out());
    for (i, id) in [1, 2, 3, 4].iter().enumerate() {
        assert_eq!(l[i]["id"], *id, "{}", l[i]);
        assert_eq!(l[i]["error"]["code"], code::HTTP, "{}", l[i]);
    }
    assert_eq!(
        l[4]["method"], "notifications/progress",
        "server messages pass"
    );
    assert_eq!(l[5]["id"], 5);
    assert_eq!(l[5]["result"]["ok"], true);
}

/// Review M1, the repin route: `--repin` rebinds the token file to the
/// new pin only when the file is bound to this server already. A file
/// holding another server's token is refused, not re-pointed.
#[test]
fn repin_refuses_a_token_bound_to_another_server() {
    let a = self_signed(&["127.0.0.1"], false);
    let b = self_signed(&["127.0.0.1"], false);
    let sa = tls_server(
        server_config(vec![a.der.clone()], a.key.clone_key()),
        stub(200),
    );
    let sb = tls_server(
        server_config(vec![b.der.clone()], b.key.clone_key()),
        stub(200),
    );
    let (dir_a, mut sys_a) = home();
    let r = lfrg_with(&mut sys_a, &["setup", &bundle(sa.port, &pin_of(&a), TOK)]);
    assert_eq!(r.code, 0, "{}", r.err());
    let (dir_b, mut sys_b) = home();
    let r = lfrg_with(&mut sys_b, &["setup", &bundle(sb.port, &pin_of(&b), TOK2)]);
    assert_eq!(r.code, 0, "{}", r.err());
    let tok_a = cfg_dir(dir_a.path()).join("token");
    // The run's own token comes from a copy of A's bound file named in
    // the environment, so only the rebind of client.toml's file can go
    // wrong.
    let own = dir_a.path().join("own-token");
    std::fs::copy(&tok_a, &own).unwrap();
    std::fs::set_permissions(&own, std::fs::Permissions::from_mode(0o600)).unwrap();
    sys_a
        .env
        .insert("LANTERNFISH_TOKEN_FILE".into(), own.display().to_string());
    let b_file = std::fs::read(cfg_dir(dir_b.path()).join("token")).unwrap();
    std::fs::write(&tok_a, &b_file).unwrap();
    let r = lfrg_with(&mut sys_a, &["setup", "--repin", &pin_of(&a)]);
    assert_eq!(r.code, 2, "{}", r.out());
    assert!(r.err().contains("set up for"), "{}", r.err());
    assert_eq!(
        std::fs::read(&tok_a).unwrap(),
        b_file,
        "the file is not re-pointed"
    );
    assert_no_token(&r, &[TOK, TOK2]);
}

// ------------------------------------------------------------ review round 2

fn write_0600(p: &Path, body: &str) {
    std::fs::write(p, body).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)).unwrap();
}

/// Environment, extra arguments, the source a refusal must name.
type Case<'a> = (Vec<(&'a str, String)>, Vec<&'a str>, &'a str);

/// R2-L1 (design decision, fail closed): with a pinned client.toml, the
/// token must be the one `lfrg setup` saved for that server. An
/// environment token, `token_command`, or an unbound file is refused,
/// naming the source, before any request.
#[test]
fn pinned_config_refuses_unbound_token_sources() {
    let c = self_signed(&["127.0.0.1"], false);
    let srv = tls_server(
        server_config(vec![c.der.clone()], c.key.clone_key()),
        stub(200),
    );
    let (dir, mut sys) = home();
    let r = lfrg_with(&mut sys, &["setup", &bundle(srv.port, &pin_of(&c), TOK)]);
    assert_eq!(r.code, 0, "{}", r.err());
    let d = cfg_dir(dir.path());
    let unbound = dir.path().join("other-token");
    write_0600(&unbound, &format!("{TOK2}\n"));
    let bound_copy = dir.path().join("bound-copy");
    std::fs::copy(d.join("token"), &bound_copy).unwrap();
    std::fs::set_permissions(&bound_copy, std::fs::Permissions::from_mode(0o600)).unwrap();
    let base_env = sys.env.clone();
    let line = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n";

    let run = |env: Vec<(&str, String)>, args: &[&str]| {
        let fk = hook_fake(None);
        let mut s = Mem {
            env: base_env.clone(),
            fake: Some(fk.clone()),
            ..Mem::default()
        };
        for (k, v) in env {
            s.env.insert(k.into(), v);
        }
        s.input = std::io::Cursor::new(line.as_bytes().to_vec());
        let mut a = vec!["mcp"];
        a.extend_from_slice(args);
        let r = lfrg_with(&mut s, &a);
        let auths = fk.auths.lock().unwrap().clone();
        (r, auths)
    };

    let cases: Vec<Case> = vec![
        (
            vec![("LANTERNFISH_TOKEN", TOK2.to_string())],
            vec![],
            "LANTERNFISH_TOKEN",
        ),
        (
            vec![("LANTERNFISH_TOKEN_FILE", unbound.display().to_string())],
            vec![],
            "LANTERNFISH_TOKEN_FILE",
        ),
        (
            vec![],
            vec!["--token-file", unbound.to_str().unwrap()],
            "--token-file",
        ),
    ];
    for (env, args, name) in cases {
        let (r, auths) = run(env, &args);
        assert_eq!(r.code, 2, "{name}: {}", r.out());
        assert!(auths.is_empty(), "{name}: a token was sent");
        assert!(r.err().contains(name), "{name}: {}", r.err());
        assert!(r.err().contains("lfrg setup"), "{name}: {}", r.err());
        assert_no_token(&r, &[TOK, TOK2]);
    }

    // Control: a file lfrg setup bound to this server is accepted.
    let (r, auths) = run(
        vec![("LANTERNFISH_TOKEN_FILE", bound_copy.display().to_string())],
        &[],
    );
    assert_eq!(auths, vec![format!("Bearer {TOK}")], "{}", r.err());

    // token_command in a pinned config.
    let toml_path = d.join("client.toml");
    let text = std::fs::read_to_string(&toml_path).unwrap();
    let edited: String = text
        .lines()
        .filter(|l| !l.starts_with("token_file"))
        .map(|l| format!("{l}\n"))
        .collect::<String>()
        + &format!("token_command = [\"/bin/echo\", \"{TOK2}\"]\n");
    write_0600(&toml_path, &edited);
    let (r, auths) = run(vec![], &[]);
    assert_eq!(r.code, 2);
    assert!(auths.is_empty(), "token_command's token was sent");
    assert!(r.err().contains("token_command"), "{}", r.err());
}

/// R2-L1: setup warns when an environment variable would override the
/// token it just saved.
#[test]
fn setup_warns_about_token_variables() {
    let c = self_signed(&["127.0.0.1"], false);
    let srv = tls_server(
        server_config(vec![c.der.clone()], c.key.clone_key()),
        stub(200),
    );
    let (_dir, mut sys) = home();
    sys.env.insert("LANTERNFISH_TOKEN".into(), TOK2.into());
    sys.env
        .insert("LANTERNFISH_TOKEN_FILE".into(), "/nonexistent/tok".into());
    let r = lfrg_with(&mut sys, &["setup", &bundle(srv.port, &pin_of(&c), TOK)]);
    assert_eq!(r.code, 0, "{}", r.err());
    assert!(r.err().contains("LANTERNFISH_TOKEN is set"), "{}", r.err());
    assert!(
        r.err().contains("LANTERNFISH_TOKEN_FILE is set"),
        "{}",
        r.err()
    );
    assert!(r.err().contains("unset"), "{}", r.err());
    assert_no_token(&r, &[TOK, TOK2]);
}

/// R2-L3: `--repin` refuses an unbound token file instead of rewriting it.
#[test]
fn repin_refuses_an_unbound_token_file() {
    let c = self_signed(&["127.0.0.1"], false);
    let srv = tls_server(
        server_config(vec![c.der.clone()], c.key.clone_key()),
        stub(200),
    );
    let (dir, mut sys) = home();
    let r = lfrg_with(&mut sys, &["setup", &bundle(srv.port, &pin_of(&c), TOK)]);
    assert_eq!(r.code, 0, "{}", r.err());
    let tok = cfg_dir(dir.path()).join("token");
    let own = format!("{TOK}\n# my own notes\n");
    write_0600(&tok, &own);
    let r = lfrg_with(&mut sys, &["setup", "--repin", &pin_of(&c)]);
    assert_eq!(r.code, 2, "{}", r.out());
    assert!(r.err().contains("lfrg setup did not write"), "{}", r.err());
    assert_eq!(std::fs::read_to_string(&tok).unwrap(), own, "not rewritten");
    assert_no_token(&r, &[TOK]);
}

// ------------------------------------------------ quick start on loopback

/// The sentence every pinned refusal of a token source ends with.
const QS_FILES: &str =
    "(for a lanternfish quick start: `lanternfish-quickstart start` rewrites lfrg's files)";

/// `lfrg setup` against a fresh TLS server with `c`: the server, the home.
fn set_up(c: &Cert, handler: Arc<Handler>) -> (TlsServer, tempfile::TempDir, Mem) {
    let srv = tls_server(
        server_config(vec![c.der.clone()], c.key.clone_key()),
        handler,
    );
    let (dir, mut sys) = home();
    let r = lfrg_with(&mut sys, &["setup", &bundle(srv.port, &pin_of(c), TOK)]);
    assert_eq!(r.code, 0, "{}", r.err());
    (srv, dir, sys)
}

#[test]
fn pinned_loopback_names_the_quickstart() {
    let c1 = self_signed(&["127.0.0.1", "localhost"], false);
    let c2 = self_signed(&["127.0.0.1", "localhost"], false);
    let (srv, _dir, mut sys) = set_up(&c1, stub(200));
    // Another server with another certificate now answers on the port.
    *srv.config.lock().unwrap() = server_config(vec![c2.der.clone()], c2.key.clone_key());
    srv.seen.lock().unwrap().clear();
    let want = format!(
        "https://127.0.0.1:{}: the server there is not the one lfrg was set up for (its \
         certificate {} is not the pinned {}); nothing was sent. If this is a lanternfish quick \
         start: start it (lanternfish-quickstart start); if it is running, another program holds \
         this port. If the server's certificate was renewed: run `lfrg setup --repin <new pin>`, \
         or, for a quick start, `lanternfish-quickstart start` rewrites lfrg's files; then \
         restart your agent, which keeps the certificate it started with.",
        srv.port,
        pin_of(&c2),
        pin_of(&c1)
    );
    for args in [&["whoami"][..], &["hello"][..]] {
        let r = lfrg_with(&mut sys, args);
        assert_ne!(r.code, 0, "{args:?}");
        assert!(r.err().contains(&want), "{args:?}: {}", r.err());
        assert_no_token(&r, &[TOK]);
    }
    let r = mcp(
        &mut sys,
        "{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"tools/list\"}\n",
    );
    let l = lines(&r);
    assert_eq!(l[0]["id"], 7);
    assert_eq!(l[0]["error"]["code"], code::UNREACHABLE);
    let m = l[0]["error"]["message"].as_str().unwrap();
    assert!(m.contains(&want), "{m}");
    assert_no_token(&r, &[TOK]);
    assert!(
        srv.seen.lock().unwrap().is_empty(),
        "the server with the other certificate read a request"
    );
}

#[test]
fn pinned_refusals_name_the_quickstart_case() {
    let c = self_signed(&["127.0.0.1", "localhost"], false);
    let (srv, dir, mut sys) = set_up(&c, stub(200));
    srv.seen.lock().unwrap().clear();
    let refused = |sys: &mut Mem, what: &str| {
        let r = lfrg_with(sys, &["whoami"]);
        assert_ne!(r.code, 0, "{what}");
        assert!(r.err().contains(QS_FILES), "{what}: {}", r.err());
        assert_no_token(&r, &[TOK, TOK2]);
    };

    // LANTERNFISH_TOKEN with a pinned config.
    sys.env.insert("LANTERNFISH_TOKEN".into(), TOK2.into());
    refused(&mut sys, "LANTERNFISH_TOKEN");
    sys.env.remove("LANTERNFISH_TOKEN");

    // LANTERNFISH_TOKEN_FILE naming a file lfrg setup did not write.
    let f = dir.path().join("own.token");
    std::fs::write(&f, format!("{TOK2}\n")).unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
    sys.env
        .insert("LANTERNFISH_TOKEN_FILE".into(), f.display().to_string());
    refused(&mut sys, "LANTERNFISH_TOKEN_FILE, unbound");

    // A bound file set up for another server.
    std::fs::write(
        &f,
        format!(
            "{TOK2}\n# lfrg setup: server=https://127.0.0.1:1 pin={}\n",
            pin_of(&c)
        ),
    )
    .unwrap();
    let r = lfrg_with(&mut sys, &["whoami"]);
    assert_ne!(r.code, 0);
    assert!(
        r.err().contains(&format!(
            "run `lfrg setup` again with the line for this server {QS_FILES}"
        )),
        "{}",
        r.err()
    );
    assert_no_token(&r, &[TOK, TOK2]);
    assert!(
        srv.seen.lock().unwrap().is_empty(),
        "a refused token source sent a request"
    );
}

/// Guard: a pinned config never speaks plaintext to its origin, so a plain
/// TCP listener there gets a TLS ClientHello and no header at all.
#[test]
fn pinned_config_sends_no_header_to_plaintext() {
    let c = self_signed(&["127.0.0.1", "localhost"], false);
    let (srv, dir, mut sys) = set_up(&c, stub(200));
    let plain = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = plain.local_addr().unwrap().port();
    // The same files, for the plain listener's port.
    let d = cfg_dir(dir.path());
    for f in ["client.toml", "token"] {
        let p = d.join(f);
        let t = std::fs::read_to_string(&p).unwrap();
        let from = format!("127.0.0.1:{}", srv.port);
        assert!(t.contains(&from), "{f}: {t}");
        std::fs::write(&p, t.replace(&from, &format!("127.0.0.1:{port}"))).unwrap();
    }
    let got = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let got2 = got.clone();
    std::thread::spawn(move || {
        for tcp in plain.incoming() {
            let Ok(mut tcp) = tcp else { continue };
            tcp.set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            let mut buf = vec![0u8; 16384];
            let n = tcp.read(&mut buf).unwrap_or(0);
            buf.truncate(n);
            got2.lock().unwrap().push(buf);
            // Dropped: the client's handshake fails.
        }
    });
    let r = lfrg_with(&mut sys, &["whoami"]);
    assert_ne!(r.code, 0);
    let r2 = mcp(
        &mut sys,
        "{\"jsonrpc\":\"2.0\",\"id\":8,\"method\":\"tools/list\"}\n",
    );
    assert_eq!(lines(&r2)[0]["id"], 8);
    let got = got.lock().unwrap().clone();
    assert!(!got.is_empty(), "lfrg did not connect");
    for b in &got {
        assert_eq!(b.first(), Some(&0x16), "not a TLS handshake: {b:02x?}");
        let lower = String::from_utf8_lossy(b).to_ascii_lowercase();
        assert!(!lower.contains("authorization") && !lower.contains("bearer"));
        assert!(!String::from_utf8_lossy(b).contains(TOK));
    }
}

/// Guard: with a pinned config, the bridge picks up a token file that was
/// replaced (bound to the same server and pin) while it ran, at its first
/// 401, and retries once.
#[test]
fn mcp_bridge_follows_a_rotated_token_when_pinned() {
    let c = self_signed(&["127.0.0.1", "localhost"], false);
    let rotate: Arc<Mutex<Option<(std::path::PathBuf, String)>>> = Arc::new(Mutex::new(None));
    let rot = rotate.clone();
    let handler: Arc<Handler> = Arc::new(move |r: &Req| {
        if r.line.starts_with("GET /v1/whoami ") {
            return (
                200,
                json!({"principal": "evaluator", "kind": "config", "expires_at": null}).to_string(),
            );
        }
        if r.header("authorization") != Some(&format!("Bearer {TOK2}")) {
            if let Some((p, t)) = rot.lock().unwrap().take() {
                std::fs::write(p, t).unwrap();
            }
            return (401, r#"{"error":{"code":"unauthorized"}}"#.into());
        }
        let v: Value = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
        (
            200,
            json!({"jsonrpc": "2.0", "id": v["id"], "result": {"tools": []}}).to_string(),
        )
    });
    let (srv, dir, mut sys) = set_up(&c, handler);
    srv.seen.lock().unwrap().clear();
    // The quick start restarts with a new token and rewrites the file
    // between the bridge's start and its first call.
    let tf = cfg_dir(dir.path()).join("token");
    *rotate.lock().unwrap() = Some((
        tf.clone(),
        format!(
            "{TOK2}\n# lfrg setup: server=https://127.0.0.1:{} pin={}\n",
            srv.port,
            pin_of(&c)
        ),
    ));
    let r = mcp(
        &mut sys,
        "{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"tools/list\"}\n",
    );
    let l = lines(&r);
    assert_eq!(l.len(), 1);
    assert_eq!(l[0]["id"], 9);
    assert!(l[0].get("result").is_some(), "{}", r.out());
    let seen = srv.seen.lock().unwrap().clone();
    let auth: Vec<_> = seen
        .iter()
        .map(|q| q.header("authorization").unwrap_or("").to_string())
        .collect();
    assert_eq!(
        auth,
        [format!("Bearer {TOK}"), format!("Bearer {TOK2}")],
        "one retry with the new token"
    );
    assert_no_token(&r, &[TOK, TOK2]);
}

// ------------------------------------------------- the quick start's files

/// One shell function of `ops/quickstart/quickstart.sh`, from `name() {`
/// to its lone `}`.
fn qs_func(name: &str) -> String {
    let s = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ops/quickstart/quickstart.sh"),
    )
    .unwrap();
    let start = s
        .find(&format!("\n{name}() {{"))
        .unwrap_or_else(|| panic!("quickstart.sh defines {name}"))
        + 1;
    let len = s[start..].find("\n}\n").unwrap() + 3;
    s[start..start + len].to_string()
}

/// The real `lfrg` with only `HOME` (and `XDG_CONFIG_HOME` when given).
fn real_lfrg(home: &Path, xdg: Option<&Path>, args: &[&str]) -> std::process::Output {
    let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_lfrg"));
    c.env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .args(args);
    if let Some(x) = xdg {
        c.env("XDG_CONFIG_HOME", x);
    }
    c.output().unwrap()
}

/// The quick start's `write_client_config` (run by bash in a throwaway
/// HOME) gives lfrg files it accepts: the https server, the pin and a
/// token file bound to both, in private directories. The real `lfrg`
/// sends the token to a TLS server with that certificate, through lfrg's
/// own client.toml and through the project's own config home, and nothing
/// to a server with another certificate on the same port.
#[test]
fn quickstart_client_files_pin_the_certificate() {
    let c1 = self_signed(&["127.0.0.1", "localhost"], false);
    let c2 = self_signed(&["127.0.0.1", "localhost"], false);
    let srv = tls_server(
        server_config(vec![c1.der.clone()], c1.key.clone_key()),
        stub(200),
    );
    let dir = tmp();
    let home = dir.path().join("home");
    let state = dir.path().join("state").join("lf-files");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(state.join("args"), "team=0\n").unwrap();
    let funcs: String = [
        "cfg_dir",
        "project_cfg_home",
        "client_mark",
        "private_dir",
        "write_private",
        "client_toml",
        "projects",
        "write_client_config",
    ]
    .iter()
    .map(|f| qs_func(f))
    .collect::<Vec<_>>()
    .join("\n");
    let script = format!(
        "set -euo pipefail\numask 077\n\
         die() {{ printf 'quickstart.sh: %s\\n' \"$*\" >&2; exit 1; }}\n\
         export HOME='{h}'; unset XDG_CONFIG_HOME\n\
         PROJECT=lf-files PORT={port} STATE='{st}'\n{funcs}\n\
         write_client_config '{TOK}' '{pin}'\n",
        h = home.display(),
        port = srv.port,
        st = state.display(),
        pin = pin_of(&c1),
    );
    let out = std::process::Command::new("bash")
        .arg("-c")
        .arg(script)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let cfg = home.join(".config/lanternfish");
    assert_eq!(mode(&cfg.join("client.toml")), 0o600);
    assert_eq!(mode(&cfg.join("quickstart-lf-files.token")), 0o600);
    let own = cfg.join("quickstart-lf-files");
    for (what, xdg) in [
        ("lfrg's client.toml", None),
        ("the project's own", Some(own.as_path())),
    ] {
        srv.seen.lock().unwrap().clear();
        let r = real_lfrg(&home, xdg, &["whoami"]);
        assert!(
            r.status.success(),
            "{what}: {}{}",
            String::from_utf8_lossy(&r.stdout),
            String::from_utf8_lossy(&r.stderr)
        );
        let seen = srv.seen.lock().unwrap().clone();
        assert!(
            seen.iter().any(|q| q.line.starts_with("GET /v1/whoami ")
                && q.header("authorization") == Some(&format!("Bearer {TOK}"))),
            "{what}: {seen:?}"
        );
    }
    // Another certificate on the port: nothing is sent.
    *srv.config.lock().unwrap() = server_config(vec![c2.der.clone()], c2.key.clone_key());
    srv.seen.lock().unwrap().clear();
    for xdg in [None, Some(own.as_path())] {
        let r = real_lfrg(&home, xdg, &["whoami"]);
        assert!(!r.status.success());
        let all = format!(
            "{}{}",
            String::from_utf8_lossy(&r.stdout),
            String::from_utf8_lossy(&r.stderr)
        );
        assert!(all.contains("is not the one lfrg was set up for"), "{all}");
        assert!(!all.contains(TOK), "{all}");
    }
    assert!(
        srv.seen.lock().unwrap().is_empty(),
        "the server with the other certificate read a request"
    );
}
