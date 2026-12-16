//! R128: the `Host` allowlist (DNS-rebinding defense) on every route of
//! the query listener, in process on `127.0.0.1:0` over the fixtures,
//! with the serving router (API only and with the web UI merged) and the
//! not-ready router:
//! - a `Host` outside the allowlist gets one refusal, byte for byte the
//!   same on every route (`/v1/tools/*`, `/v1/identity`, `/api/search`,
//!   `/mcp`, the UI's pages, unknown paths), for every credential (none, a
//!   refused one, a valid one) and every target, before the token is
//!   looked at;
//! - every allowed form (the loopback names with and without a port, the
//!   bind address, configured names, `host:port` entries, the UI's public
//!   authority) still reaches every route;
//! - `/healthz` and the RFC 9728 document stay outside the check, as they
//!   stay outside authentication and the `Origin` check (design
//!   p5-server §9, threat model B1): probes reach them by IP.

#[path = "support/web.rs"]
mod web;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use lanternfish_server::http::{HttpConfig, not_ready_router};
use lanternfish_server::principal::{AuthError, Authenticator, Principal};
use lanternfish_server::resource_meta::ResourceMetadata;
use lanternfish_server::toolset::Toolset;
use lanternfish_server::web::login::{
    AuthRequest, CodeFlow, Exchanged, LoginOutcome, TokenRequest,
};
use serde_json::{Value, json};
use web::*;

const META_PATH: &str = "/.well-known/oauth-protected-resource/mcp";

/// Counts every authentication attempt, then delegates.
#[derive(Debug)]
struct Counting {
    inner: Arc<dyn Authenticator>,
    calls: Arc<AtomicUsize>,
}

impl Authenticator for Counting {
    fn authenticate(&self, bearer: &str) -> Result<Principal, AuthError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.authenticate(bearer)
    }
    fn authenticate_header(&self, header: Option<&str>) -> Result<Principal, AuthError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.authenticate_header(header)
    }
}

fn counting() -> (Arc<dyn Authenticator>, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    (
        Arc::new(Counting {
            inner: tokens(),
            calls: calls.clone(),
        }),
        calls,
    )
}

/// A router on `127.0.0.1:0`; returns the address.
fn serve_app(app: axum::Router) -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let addr = l.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let l = tokio::net::TcpListener::from_std(l).unwrap();
            axum::serve(l, app).await.unwrap();
        });
    });
    addr
}

/// `(status, sorted headers without date, body)`.
type Seen = (u16, Vec<(String, String)>, Vec<u8>);

fn seen(r: &Resp) -> Seen {
    let mut hs: Vec<_> = r
        .headers
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
        .filter(|(k, _)| k != "date")
        .collect();
    hs.sort();
    (r.status, hs, r.body.clone())
}

const SEARCH: &str = r#"{"query":"HttpClient"}"#;
const API_SEARCH: &str = r#"{"Q":"HttpClient"}"#;
const MCP_INIT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#;

/// `(label, method, path, extra headers, body)`.
type Req = (
    &'static str,
    &'static str,
    String,
    Vec<(&'static str, &'static str)>,
    String,
);

/// One request of each route family. The targets differ (a visible and a
/// nonexistent repository, a known and an unknown tool) so a refusal that
/// depended on them would show.
fn requests(ui: bool) -> Vec<Req> {
    let json_ct = vec![("Content-Type", "application/json")];
    let mcp_h = vec![
        ("Content-Type", "application/json"),
        ("Accept", "application/json, text/event-stream"),
    ];
    let mut v = vec![
        (
            "tools",
            "POST",
            "/v1/tools/search_code".into(),
            json_ct.clone(),
            SEARCH.into(),
        ),
        (
            "tools visible repo",
            "POST",
            "/v1/tools/read_file".into(),
            json_ct.clone(),
            json!({"repo": "fixtures/alpha", "path": "README.md"}).to_string(),
        ),
        (
            "tools nonexistent repo",
            "POST",
            "/v1/tools/read_file".into(),
            json_ct.clone(),
            json!({"repo": "fixtures/nope", "path": "README.md"}).to_string(),
        ),
        (
            "unknown tool",
            "POST",
            "/v1/tools/nope".into(),
            json_ct.clone(),
            "{}".into(),
        ),
        (
            "identity",
            "GET",
            "/v1/identity".into(),
            vec![],
            String::new(),
        ),
        ("whoami", "GET", "/v1/whoami".into(), vec![], String::new()),
        (
            "api search",
            "POST",
            "/api/search".into(),
            json_ct.clone(),
            API_SEARCH.into(),
        ),
        ("mcp", "POST", "/mcp".into(), mcp_h, MCP_INIT.into()),
        ("unknown path", "GET", "/nope".into(), vec![], String::new()),
    ];
    if ui {
        v.extend([
            (
                "ui search",
                "GET",
                "/search?q=x".into(),
                vec![],
                String::new(),
            ),
            ("ui login", "GET", "/login".into(), vec![], String::new()),
            ("ui root", "GET", "/".into(), vec![], String::new()),
            (
                "ui login post",
                "POST",
                "/login".into(),
                vec![("Content-Type", "application/x-www-form-urlencoded")],
                format!("token={ALICE}&csrf=x"),
            ),
        ]);
    }
    v
}

/// The `Host` headers of a request that must be refused (none: no `Host`
/// at all), and whether the request target is absolute-form naming
/// `evil.test` (RFC 9112 §3.2.2: its authority must be allowed too).
/// Every router here has [`configured`]'s list on top of the defaults.
fn foreign(port: &str) -> Vec<(Vec<String>, bool)> {
    let one = |h: &str| (vec![h.to_string()], false);
    let lp = format!("127.0.0.1:{port}");
    vec![
        one("evil.test"),
        one(&format!("evil.test:{port}")),
        one("localhost.evil.test"),
        one("127.0.0.1.evil.test"),
        one("search.example.test.evil.test"),
        one("alice@localhost"),
        one(""),
        // Other loopback or wildcard addresses are not the loopback names.
        one("127.0.0.2"),
        one(&format!("127.0.0.2:{port}")),
        one("0.0.0.0"),
        one(&format!("0.0.0.0:{port}")),
        // Trailing dots: another spelling, refused (fail closed).
        one("localhost."),
        one(&format!("localhost.:{port}")),
        one("search.example.test."),
        // A `host:port` entry on another port, and without its port.
        one("api.example.test"),
        one("api.example.test:9443"),
        // Not a valid authority: a space, a port that is not digits.
        one("evil test"),
        one("127.0.0.1:notaport"),
        one("localhost:"),
        one("localhost:99999"),
        // Two different `Host` headers, in both orders.
        (vec![lp.clone(), "evil.test".into()], false),
        (vec!["evil.test".into(), lp.clone()], false),
        // No `Host` header at all (HTTP/1.1, origin-form).
        (vec![], false),
        // An allowed `Host` with an absolute-form target naming another.
        (vec![lp.clone()], true),
        (vec!["localhost".into()], true),
    ]
}

/// Every request of `requests(ui)` with every foreign `Host` shape and
/// every credential: one answer, and no authentication attempt.
fn assert_one_refusal(addr: &str, ui: bool, calls: &AtomicUsize) -> Seen {
    let port = addr.rsplit_once(':').unwrap().1;
    let alice = format!("Bearer {ALICE}");
    let creds: [Vec<(&str, &str)>; 4] = [
        vec![],
        vec![("Authorization", "Bearer nope")],
        vec![("Authorization", alice.as_str())],
        vec![
            ("Authorization", alice.as_str()),
            ("Origin", "http://evil.test"),
        ],
    ];
    let before = calls.load(Ordering::SeqCst);
    let mut first: Option<Seen> = None;
    // Every request that was not refused: `(route, Host, credential,
    // status)`, reported together so one run shows every route.
    let mut through = Vec::new();
    for (hosts, absolute) in foreign(port) {
        for (label, method, path, extra, body) in requests(ui) {
            let target = if absolute {
                format!("http://evil.test{path}")
            } else {
                path.clone()
            };
            for (cred_label, cred) in ["none", "refused", "valid", "valid+Origin"]
                .iter()
                .zip(&creds)
            {
                let mut h: Vec<(&str, &str)> = hosts.iter().map(|v| ("Host", v.as_str())).collect();
                h.extend(extra.iter().copied());
                h.extend(cred.iter().copied());
                let r = raw(addr, method, &target, &h, body.as_bytes());
                if r.status != 403 {
                    through.push(format!(
                        "{label} {target} Host={hosts:?} token={cred_label} -> {}",
                        r.status
                    ));
                    continue;
                }
                let s = seen(&r);
                match &first {
                    None => first = Some(s),
                    Some(f) if f != &s => through.push(format!(
                        "{label} {target} Host={hosts:?} token={cred_label} -> 403, another answer: {}",
                        String::from_utf8_lossy(&r.body)
                    )),
                    Some(_) => {}
                }
            }
        }
    }
    let mut shapes: Vec<_> = through
        .iter()
        .filter(|t| t.starts_with("tools /v1/tools/search_code") || t.starts_with("tools http://"))
        .collect();
    shapes.dedup();
    assert!(
        through.is_empty(),
        "{} requests with a foreign Host were not refused; on /v1/tools/search_code:\n{}",
        through.len(),
        shapes
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    );
    // Two `Host` headers, even two allowed ones.
    let two = raw(
        addr,
        "POST",
        "/v1/tools/search_code",
        &[
            ("Host", "127.0.0.1"),
            ("Host", "127.0.0.1"),
            ("Authorization", &alice),
        ],
        SEARCH.as_bytes(),
    );
    assert_eq!(first.as_ref(), Some(&seen(&two)), "two Host headers");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        before,
        "a refused Host never reaches authentication"
    );
    first.unwrap()
}

/// The refusal names nothing but the cause.
fn assert_refusal_shape(s: &Seen) {
    let v: Value = serde_json::from_slice(&s.2).unwrap();
    assert_eq!(v, json!({"error": {"code": "forbidden_host"}}));
    assert!(
        s.1.iter()
            .all(|(k, _)| k != "www-authenticate" && k != "set-cookie"),
        "{:?}",
        s.1
    );
}

/// The red test: on `main`, `/v1/*` and `/api/search` answer 200 with a
/// valid token (401 without) whatever the `Host`.
#[test]
fn foreign_host_is_one_refusal_on_every_route_before_auth() {
    // API only.
    let (auth, calls) = counting();
    let api = serve(core(), auth, None, |cfg| {
        cfg.ui = None;
        configured(cfg);
    });
    let a = assert_one_refusal(&api.addr, false, &calls);
    assert_refusal_shape(&a);
    // With the UI merged.
    let (auth, calls) = counting();
    let ui = serve(core(), auth, None, configured);
    let b = assert_one_refusal(&ui.addr, true, &calls);
    // The not-ready router.
    let (auth, calls) = counting();
    let mut cfg = HttpConfig::default();
    configured(&mut cfg);
    let nr = serve_app(not_ready_router(Toolset::default(), auth, &cfg));
    let c = assert_one_refusal(&nr, false, &calls);
    assert_eq!(a, b, "the UI changes nothing in the refusal");
    assert_eq!(a, c, "the not-ready router refuses alike");
}

/// A configured allowlist: names, `host:port` entries, and every
/// default form.
fn configured(cfg: &mut HttpConfig) {
    cfg.allowed_hosts
        .extend(["search.example.test".into(), "api.example.test:8443".into()]);
}

fn allowed_hosts(port: &str) -> Vec<String> {
    vec![
        format!("127.0.0.1:{port}"),
        "127.0.0.1".into(),
        format!("localhost:{port}"),
        "localhost".into(),
        format!("LocalHost:{port}"),
        format!("[::1]:{port}"),
        "[::1]".into(),
        "search.example.test".into(),
        "search.example.test:443".into(),
        "SEARCH.example.test".into(),
        "api.example.test:8443".into(),
    ]
}

/// The answer of every API route with `Host` = the bind address, the
/// reference the allowed forms are compared to.
fn api_answers(addr: &str, host: &str, tok: Option<&str>) -> Vec<(String, u16, Vec<u8>)> {
    let auth = tok.map(|t| format!("Bearer {t}"));
    requests(false)
        .into_iter()
        .map(|(label, method, path, extra, body)| {
            let mut h: Vec<(&str, &str)> = vec![("Host", host)];
            h.extend(extra.iter().copied());
            if let Some(a) = &auth {
                h.push(("Authorization", a));
            }
            let r = raw(addr, method, &path, &h, body.as_bytes());
            let body = if label == "mcp" {
                // The MCP answer carries no per-request state but its
                // framing; compare its JSON.
                match serde_json::from_slice::<Value>(&r.body) {
                    Ok(v) => v.to_string().into_bytes(),
                    Err(_) => r.body,
                }
            } else {
                r.body
            };
            (label.to_string(), r.status, body)
        })
        .collect()
}

#[test]
fn allowed_hosts_reach_every_route() {
    let srv = serve(core(), tokens(), None, |cfg| {
        cfg.ui = None;
        configured(cfg);
    });
    let port = srv.addr.rsplit_once(':').unwrap().1;
    let want = api_answers(&srv.addr, &srv.addr, Some(ALICE));
    let statuses: Vec<_> = want.iter().map(|(l, s, _)| (l.as_str(), *s)).collect();
    assert_eq!(
        statuses,
        [
            ("tools", 200),
            ("tools visible repo", 200),
            ("tools nonexistent repo", 400),
            ("unknown tool", 404),
            ("identity", 404),
            ("whoami", 200),
            ("api search", 200),
            ("mcp", 200),
            ("unknown path", 404),
        ],
        "{want:?}"
    );
    let unauth = api_answers(&srv.addr, &srv.addr, None);
    assert!(unauth.iter().all(|(_, s, _)| *s == 401), "{unauth:?}");
    for host in allowed_hosts(port) {
        assert_eq!(
            api_answers(&srv.addr, &host, Some(ALICE)),
            want,
            "Host {host:?}"
        );
        assert_eq!(api_answers(&srv.addr, &host, None), unauth, "Host {host:?}");
    }
    // An absolute-form target naming an allowed authority, with an allowed
    // `Host`, reaches the route as an origin-form request does.
    for (host, authority) in [
        (srv.addr.clone(), srv.addr.clone()),
        ("localhost".to_string(), format!("localhost:{port}")),
        (
            "search.example.test".to_string(),
            "search.example.test".to_string(),
        ),
    ] {
        let r = raw(
            &srv.addr,
            "POST",
            &format!("http://{authority}/v1/tools/search_code"),
            &[
                ("Host", host.as_str()),
                ("Content-Type", "application/json"),
                ("Authorization", &format!("Bearer {ALICE}")),
            ],
            SEARCH.as_bytes(),
        );
        assert_eq!(r.status, 200, "{authority}: {}", r.text());
    }
    // A `host:port` entry matches that port only.
    let (auth, calls) = counting();
    let srv = serve(core(), auth, None, |cfg| {
        cfg.ui = None;
        configured(cfg);
    });
    for host in ["api.example.test", "api.example.test:8080", "example.test"] {
        let r = raw(
            &srv.addr,
            "POST",
            "/v1/tools/search_code",
            &[
                ("Host", host),
                ("Authorization", &format!("Bearer {ALICE}")),
            ],
            SEARCH.as_bytes(),
        );
        assert_eq!(r.status, 403, "{host}");
        assert_refusal_shape(&seen(&r));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

/// The UI's public authority is allowed on every route without being
/// configured (the daemon adds it for `/mcp` too); the UI's own guard
/// still answers an allowed name that is not its public authority.
#[test]
fn the_public_authority_reaches_every_route() {
    let srv = serve(
        core(),
        tokens(),
        Some("https://code.example.test:8443"),
        |_| {},
    );
    let want = api_answers(&srv.addr, &srv.addr, Some(ALICE));
    assert_eq!(
        api_answers(&srv.addr, "code.example.test:8443", Some(ALICE)),
        want
    );
    let r = raw(
        &srv.addr,
        "GET",
        "/login",
        &[("Host", "code.example.test:8443")],
        b"",
    );
    assert_eq!(r.status, 200);
    // An allowed loopback name that is not the public authority: the UI's
    // own 400 (design web-ui §2.4), not the allowlist's 403.
    let r = raw(&srv.addr, "GET", "/login", &[("Host", "localhost")], b"");
    assert_eq!(r.status, 400);
    // Another port of the public name is foreign.
    let r = raw(
        &srv.addr,
        "GET",
        "/login",
        &[("Host", "code.example.test:9443")],
        b"",
    );
    assert_eq!(r.status, 403);
    assert_refusal_shape(&seen(&r));
}

/// Health and the RFC 9728 document answer whatever the `Host`: they are
/// unauthenticated, outside the `Origin` check, name nothing, and probes
/// reach them by IP.
#[test]
fn healthz_and_metadata_answer_any_host() {
    let meta = Arc::new(
        ResourceMetadata::new(
            "https://search.example.test/mcp",
            "https://idp.example.test/realms/r",
        )
        .unwrap(),
    );
    let m = meta.clone();
    let srv = serve(core(), tokens(), None, move |cfg| {
        cfg.resource_metadata = Some(m);
    });
    let mut cfg = HttpConfig {
        resource_metadata: Some(meta),
        ..HttpConfig::default()
    };
    configured(&mut cfg);
    let nr = serve_app(not_ready_router(Toolset::default(), tokens(), &cfg));
    for host in ["evil.test", "10.1.2.3:8080", "127.0.0.1"] {
        let r = raw(&srv.addr, "GET", "/healthz", &[("Host", host)], b"");
        assert_eq!((r.status, r.text().as_str()), (200, "ok"), "{host}");
        let r = raw(&nr, "GET", "/healthz", &[("Host", host)], b"");
        assert_eq!((r.status, r.text().as_str()), (503, "not_ready"), "{host}");
        for addr in [srv.addr.as_str(), nr.as_str()] {
            let r = raw(addr, "GET", META_PATH, &[("Host", host)], b"");
            assert_eq!(r.status, 200, "{host}");
        }
    }
    // Byte for byte: a foreign `Host` gets exactly the loopback answer.
    for addr in [srv.addr.as_str(), nr.as_str()] {
        for path in ["/healthz", META_PATH] {
            let ok = seen(&raw(addr, "GET", path, &[("Host", "127.0.0.1")], b""));
            assert_ne!(ok.0, 403, "{path}");
            for host in ["evil.test", "127.0.0.1.evil.test", "127.0.0.2"] {
                let r = seen(&raw(addr, "GET", path, &[("Host", host)], b""));
                assert_eq!(r, ok, "{addr}{path} Host {host}");
            }
        }
    }
}

/// A code flow that counts every call: a refused `Host` must reach none.
#[derive(Debug, Default)]
struct CountingFlow {
    calls: AtomicUsize,
}

impl CodeFlow for CountingFlow {
    fn authorize_url(&self, a: &AuthRequest<'_>) -> Option<String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Some(format!("https://idp.example.test/auth?state={}", a.state))
    }
    fn form_action_origin(&self) -> Option<String> {
        Some("https://idp.example.test".into())
    }
    fn end_session_url(&self, _post_logout_redirect_uri: &str) -> Option<String> {
        None
    }
    fn exchange(&self, _t: &TokenRequest<'_>) -> Result<Exchanged, ()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(())
    }
    fn observe(&self, _outcome: LoginOutcome) {
        self.calls.fetch_add(1, Ordering::SeqCst);
    }
}

/// The OIDC sign-in callback is behind the same check: a foreign `Host`
/// gets the shared refusal, and the code flow is never consulted.
#[test]
fn auth_callback_refuses_a_foreign_host() {
    let flow = Arc::new(CountingFlow::default());
    let cf: Arc<dyn CodeFlow> = flow.clone();
    let srv = serve(core(), tokens(), None, |c| {
        c.ui.as_mut().unwrap().code_flow = Some(cf);
    });
    let api = serve(core(), tokens(), None, |c| c.ui = None);
    let reference = seen(&raw(
        &api.addr,
        "GET",
        "/v1/identity",
        &[("Host", "evil.test")],
        b"",
    ));
    assert_refusal_shape(&reference);
    let port = srv.addr.rsplit_once(':').unwrap().1;
    for host in ["evil.test".to_string(), format!("evil.test:{port}")] {
        let r = raw(
            &srv.addr,
            "GET",
            "/auth/callback?code=c&state=s",
            &[("Host", host.as_str()), ("Cookie", "lf_login=x")],
            b"",
        );
        assert_eq!(seen(&r), reference, "Host {host}");
    }
    assert_eq!(flow.calls.load(Ordering::SeqCst), 0);
    // The public authority reaches the callback (which refuses the
    // unknown state on its own terms).
    let r = raw(
        &srv.addr,
        "GET",
        "/auth/callback?code=c&state=s",
        &[("Host", srv.addr.as_str())],
        b"",
    );
    assert_ne!(r.status, 403, "{}", r.text());
}

/// A public URL that writes out its scheme's default port
/// (`https://code.example.test:443`): a browser sends `Host:
/// code.example.test`, which every route accepts; another port of the
/// name stays foreign.
#[test]
fn an_explicit_default_port_in_the_public_url_accepts_the_portless_host() {
    let srv = serve(
        core(),
        tokens(),
        Some("https://code.example.test:443"),
        |_| {},
    );
    let want = api_answers(&srv.addr, &srv.addr, Some(ALICE));
    for host in ["code.example.test", "code.example.test:443"] {
        assert_eq!(
            api_answers(&srv.addr, host, Some(ALICE)),
            want,
            "Host {host}"
        );
    }
    for host in ["code.example.test:8443", "code.example.test:80"] {
        let r = raw(
            &srv.addr,
            "POST",
            "/v1/tools/search_code",
            &[
                ("Host", host),
                ("Authorization", &format!("Bearer {ALICE}")),
            ],
            SEARCH.as_bytes(),
        );
        assert_eq!(r.status, 403, "{host}");
    }
}
