//! The browser UI's OIDC sign-in (design `web-ui.md` §5.4, test plan
//! items 21–26, 34, 35): the authorization-code flow with PKCE against a
//! fake provider on localhost TLS (TEST-ONLY CA), the UI routes of an
//! in-process router over the fixture index, and the daemon binary end to
//! end. Everything is fixture-verified only: no real identity provider and
//! no browser.
//!
//! - **21** the happy path: the authorization redirect (S256 challenge of
//!   the verifier the token request carries, exact `redirect_uri`), the
//!   token request (verifier, client authentication), a session whose
//!   principal is the bearer path's for the same token.
//! - **22** every refusal is one fixed page; PKCE `S256` is required
//!   before a flow starts.
//! - **23** the session ends with its token: `exp`, a withdrawn `kid`, a
//!   stale key set.
//! - **24** ID-token claims never reach the principal; a user-editable
//!   `principal_claim` is still refused with the UI on.
//! - **25, 35** `check-config` rules of §5.8 and the `sub` warning.
//! - **26** the daemon's log holds no code, verifier, token segment, cookie
//!   value or client secret (and `lf_ui_login_total` counts).
//! - **34** `form-action` lists the authorization endpoint's origin only;
//!   a signed-out GET form submission ends in a 303 to the provider.

#[path = "../../lanternfish-server/tests/support/answers.rs"]
mod answers;
#[path = "../../lanternfish-server/tests/support/fixture_dir.rs"]
mod fixture_dirs;
#[path = "../../lanternfish-server/tests/support/ticks.rs"]
mod ticks;

mod common;
mod oidc_util;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use answers::{Answers, assert_at_once, assert_none_blocked};
use lanternfish_core::{Engine, fixtures};
use lanternfish_daemon::config::Config;
use lanternfish_daemon::oidc::jwks::{CacheConfig, DiscoveryCell, HttpFetch, JwksCache, JwksFetch};
use lanternfish_daemon::oidc::login::{CodeFlow, basic_auth};
use lanternfish_daemon::oidc::{OidcAuthenticator, Settings};
use lanternfish_index::SpikeEngine;
use lanternfish_server::clock::ManualClock;
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::http::{HttpConfig, router};
use lanternfish_server::principal::{AuthError, Authenticator, KEY_REFETCH_WAIT, Principal};
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::visibility::RefSetVisibility;
use lanternfish_server::web::login::s256;
use lanternfish_server::web::url::{decode_query, encode_component};
use oidc_util::{FakeFetch, RSA_A, RSA_B, Signer, TlsServer, jwks};
use serde_json::{Value, json};
use ticks::Ticks;

const T0: u64 = 1_800_000_000;
const PUBLIC: &str = "https://lf.example.test";
const AUTHORITY: &str = "lf.example.test";
const CLIENT: &str = "lf-ui";
const SECRET: &str = "ui-secret-7d41c09e";

// ------------------------------------------------------------------ world

struct Fixture {
    _dir: tempfile::TempDir,
    snap: Arc<dyn IndexSnapshot>,
}

fn fixture() -> &'static Fixture {
    static F: OnceLock<Fixture> = OnceLock::new();
    F.get_or_init(|| {
        let dir = fixture_dirs::static_tempdir();
        let m = fixtures::build(&dir.path().join("fixtures")).unwrap();
        let idx = dir.path().join("idx");
        std::fs::create_dir_all(&idx).unwrap();
        SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
        let snap: Arc<dyn IndexSnapshot> = Arc::new(SpikeSnapshot::open(&m, &idx, 1).unwrap());
        Fixture { _dir: dir, snap }
    })
}

/// alice sees `fixtures/edge` (whose `crlf.txt` holds `CRLF_MARKER`);
/// mallory sees `fixtures/vendorer` only.
fn core(clock: Arc<ManualClock>) -> Arc<Core> {
    let now = lanternfish_server::clock::Clock::now(clock.as_ref());
    let vis = RefSetVisibility::from_rules(
        [
            ("oidc:alice", &["fixtures/edge"][..]),
            ("oidc:mallory", &["fixtures/vendorer"][..]),
        ],
        now,
    )
    .unwrap();
    Arc::new(Core::with_config(
        Arc::new(StaticSource::new(fixture().snap.clone())),
        Arc::new(vis),
        clock,
        CoreConfig::default(),
    ))
}

/// Serve `app` on 127.0.0.1 from a runtime thread; the address.
fn serve(app: axum::Router) -> String {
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

// ----------------------------------------------------------------- client

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Resp {
    fn header(&self, n: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(n))
            .map(|(_, v)| v.as_str())
    }
    fn cookies(&self) -> Vec<(String, String)> {
        self.headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
            .filter_map(|(_, v)| {
                let first = v.split(';').next()?;
                let (n, v) = first.split_once('=')?;
                Some((n.to_string(), v.to_string()))
            })
            .collect()
    }
    fn cookie(&self, name: &str) -> Option<String> {
        self.cookies()
            .into_iter()
            .find(|(n, v)| n == name && !v.is_empty())
            .map(|(_, v)| v)
    }
    /// The pending-login cookie this response sets, as `name=value`.
    fn login_cookie(&self) -> Option<String> {
        self.cookies()
            .into_iter()
            .find(|(n, v)| n.starts_with(LOGIN) && !v.is_empty())
            .map(|(n, v)| format!("{n}={v}"))
    }
    /// Every `Set-Cookie` value.
    fn set_cookies(&self) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
            .map(|(_, v)| v.as_str())
            .collect()
    }
}

/// A browser's cookie jar for one origin: applies `Set-Cookie` (a
/// `Max-Age=0` deletes) and sends every cookie it holds.
#[derive(Default)]
struct Jar(Vec<(String, String)>);

impl Jar {
    fn apply(&mut self, r: &Resp) {
        for c in r.set_cookies() {
            let first = c.split(';').next().unwrap();
            let (n, v) = first.split_once('=').unwrap();
            self.0.retain(|(m, _)| m != n);
            if !c.contains("Max-Age=0") {
                self.0.push((n.to_string(), v.to_string()));
            }
        }
    }
    fn header(&self) -> String {
        self.0
            .iter()
            .map(|(n, v)| format!("{n}={v}"))
            .collect::<Vec<_>>()
            .join("; ")
    }
    fn names(&self, prefix: &str) -> usize {
        self.0.iter().filter(|(n, _)| n.starts_with(prefix)).count()
    }
    /// A GET with every cookie; the answer is applied.
    fn get(&mut self, addr: &str, path: &str) -> Resp {
        let h = self.header();
        let r = if h.is_empty() {
            req(addr, "GET", path, &[], "")
        } else {
            req(addr, "GET", path, &[("Cookie", &h)], "")
        };
        self.apply(&r);
        r
    }
}

/// The pending-login cookie name of a sign-in whose `state` is `state`
/// (D36), derived here independently of the server's code.
fn login_name(state: &str) -> String {
    let h = blake3::derive_key(
        "lanternfish web-ui 2026-12-03 pending-login cookie name",
        state.as_bytes(),
    );
    format!(
        "{LOGIN}{}",
        &lanternfish_daemon::oidc::b64::encode(&h)[..22]
    )
}

/// The `Set-Cookie` that clears `name`.
fn cleared(name: &str) -> String {
    format!("{name}=; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=0")
}

/// The "signed out here" marker as a stale-`auth_time` refusal sets it
/// (D39 review), and as a sign-out sets it.
const MARKER_SET: &str =
    "__Host-lf_signed_out=1; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=86400";

thread_local! {
    /// Every UI response this test thread received: `(path, status line,
    /// headers and body)` (D39 sweep).
    static SEEN: std::cell::RefCell<Vec<(String, String)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Every ID token the fake provider issued on this thread.
    static ISSUED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// D39 review: no ID token appears in any response of the suite, but once,
/// as the provider sign-out form's hidden `id_token_hint`, on the
/// signed-out page. Run by every harness when it is dropped.
fn sweep_id_tokens() {
    let seen = SEEN.with(|s| std::mem::take(&mut *s.borrow_mut()));
    let issued = ISSUED.with(|s| std::mem::take(&mut *s.borrow_mut()));
    for id in &issued {
        let hint = format!("name=\"id_token_hint\" value=\"{id}\"");
        for (path, text) in &seen {
            let n = text.matches(id.as_str()).count();
            let allowed = path.starts_with("/login?signed_out=1")
                && n == 1
                && text.matches(&hint).count() == 1;
            assert!(n == 0 || allowed, "an ID token in the answer to {path}");
        }
    }
}

impl Drop for H {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            sweep_id_tokens();
        }
    }
}

/// One HTTP/1.1 request to the UI, with `Host` the public authority;
/// its answer is recorded for [`sweep_id_tokens`].
fn req(addr: &str, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Resp {
    let r = req_unswept(addr, method, path, headers, body);
    let mut text = String::new();
    for (k, v) in &r.headers {
        text.push_str(&format!("{k}: {v}\n"));
    }
    text.push_str(&r.body);
    SEEN.with(|s| s.borrow_mut().push((path.to_string(), text)));
    r
}

fn req_unswept(addr: &str, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Resp {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let mut r = format!("{method} {path} HTTP/1.1\r\nHost: {AUTHORITY}\r\nConnection: close\r\n");
    for (k, v) in headers {
        r.push_str(&format!("{k}: {v}\r\n"));
    }
    r.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    s.write_all(r.as_bytes()).unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).unwrap();
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8(raw[..end].to_vec()).unwrap();
    let mut lines = head.lines();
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
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    Resp {
        status,
        headers,
        body: String::from_utf8_lossy(&raw[end + 4..]).to_string(),
    }
}

fn get(addr: &str, path: &str, cookie: Option<(&str, &str)>) -> Resp {
    match cookie {
        Some((n, v)) => req(addr, "GET", path, &[("Cookie", &format!("{n}={v}"))], ""),
        None => req(addr, "GET", path, &[], ""),
    }
}

fn query_of(url: &str) -> Vec<(String, String)> {
    decode_query(url.split_once('?').map_or("", |(_, q)| q)).unwrap()
}

fn param<'a>(q: &'a [(String, String)], k: &str) -> &'a str {
    let v: Vec<&str> = q
        .iter()
        .filter(|(n, _)| n == k)
        .map(|(_, v)| v.as_str())
        .collect();
    assert_eq!(v.len(), 1, "{k} in {q:?}");
    v[0]
}

/// The prefix of every OIDC pending-login cookie name (D36).
const LOGIN: &str = "__Host-lf_login_";
const SESSION: &str = "__Host-lf_session";

// ---------------------------------------------------------------- harness

/// The authenticator the server is given: the real one, with a record of
/// which refusals waited for a key-set fetch and how those waits ended. It
/// tells the two apart without timing a request.
#[derive(Debug)]
struct Watched {
    inner: Arc<OidcAuthenticator>,
    fetch: Arc<FakeFetch>,
    /// Refusals told to wait for the pending fetch.
    waits: AtomicUsize,
    /// Waits that a fetch ended (the others ran out their bound).
    again: AtomicUsize,
    /// Let the held fetch answer once the next refusal has been told
    /// whether to wait.
    release: AtomicBool,
    /// While set, a refusal told to wait stays at that point: its wait
    /// begins only when the test clears this.
    at_wait: AtomicBool,
    /// Refusals that have been told to wait and were let go to do so.
    begun: AtomicUsize,
}

impl Watched {
    fn waits(&self) -> usize {
        self.waits.load(Ordering::SeqCst)
    }
    fn begun(&self) -> usize {
        self.begun.load(Ordering::SeqCst)
    }
    fn again(&self) -> usize {
        self.again.load(Ordering::SeqCst)
    }
    /// Hold the next fetch until a refusal has asked whether to wait for
    /// it, so that the fetch is still pending then on any machine.
    fn hold_until_asked(&self) {
        self.release.store(true, Ordering::SeqCst);
        self.fetch.hold.store(true, Ordering::SeqCst);
    }
}

impl Authenticator for Watched {
    fn authenticate(&self, bearer: &str) -> Result<Principal, AuthError> {
        self.inner.authenticate(bearer)
    }
    fn authenticate_again(&self, bearer: &str) -> Result<Principal, AuthError> {
        self.again.fetch_add(1, Ordering::SeqCst);
        self.inner.authenticate_again(bearer)
    }
    fn key_epoch(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        self.inner.key_epoch()
    }
    fn key_refetch_may_help(&self, bearer: &str, epoch: u64) -> bool {
        let may = self.inner.key_refetch_may_help(bearer, epoch);
        if may {
            self.waits.fetch_add(1, Ordering::SeqCst);
        }
        if self.release.swap(false, Ordering::SeqCst) {
            self.fetch.hold.store(false, Ordering::SeqCst);
        }
        if may && self.at_wait.load(Ordering::SeqCst) {
            // The other requests of this runtime go on meanwhile.
            tokio::task::block_in_place(|| {
                while self.at_wait.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
            });
        }
        if may {
            self.begun.fetch_add(1, Ordering::SeqCst);
        }
        may
    }
}

/// Releases a held fetch when dropped, so that the refresher can be joined
/// (also when an assertion fails).
struct Unhold(Arc<FakeFetch>);

impl Drop for Unhold {
    fn drop(&mut self) {
        self.0.hold.store(false, Ordering::SeqCst);
    }
}

struct H {
    srv: TlsServer,
    iss: String,
    signer: Signer,
    clock: Arc<ManualClock>,
    fetch: Arc<FakeFetch>,
    cache: Arc<JwksCache>,
    auth: Arc<OidcAuthenticator>,
    watched: Arc<Watched>,
    answers: Answers,
    flow: Arc<CodeFlow>,
    addr: String,
    _dir: tempfile::TempDir,
}

/// What the provider's discovery document says.
enum Mode {
    /// Discovery with these `code_challenge_methods_supported` (`None`:
    /// the member is absent); `confirmed` sets `pkce_s256_confirmed`.
    Discovery {
        methods: Option<Vec<&'static str>>,
        confirmed: bool,
    },
    /// Explicit endpoints (`pkce_s256_confirmed = true`), optionally with
    /// the authorization endpoint on another origin.
    Explicit { cross_authorize: bool },
    /// Discovery with `S256`, whose `end_session_endpoint` is on another
    /// origin ([`CROSS_LOGOUT`]; `endpoints_cross_origin = true`).
    CrossLogout,
}

/// The end-session endpoint of [`Mode::CrossLogout`].
const CROSS_LOGOUT: &str = "https://logout.example.test/oidc/logout";

fn ui_toml(iss: &str, secret: &Path, mode: &Mode, scopes: &str) -> String {
    let mut s = format!(
        "[serve.ui]\nenabled = true\npublic_url = \"{PUBLIC}\"\n\n[serve.ui.oidc]\n\
         client_id = \"{CLIENT}\"\nclient_secret = \"file:{}\"\nscopes = {scopes}\n",
        secret.display()
    );
    match mode {
        Mode::Discovery { confirmed, .. } => {
            if *confirmed {
                s.push_str("pkce_s256_confirmed = true\n");
            }
        }
        Mode::CrossLogout => s.push_str("endpoints_cross_origin = true\n"),
        Mode::Explicit { cross_authorize } => {
            let a = if *cross_authorize {
                "https://login.example.test/authorize".to_string()
            } else {
                format!("{iss}/auth")
            };
            s.push_str(&format!(
                "authorization_endpoint = \"{a}\"\ntoken_endpoint = \"{iss}/token\"\n\
                 pkce_s256_confirmed = true\n"
            ));
            if *cross_authorize {
                s.push_str("endpoints_cross_origin = true\n");
            }
        }
    }
    s
}

fn harness(mode: Mode) -> H {
    harness_n(
        mode,
        lanternfish_server::web::DEFAULT_MAX_CONCURRENT_EXCHANGES,
    )
}

/// [`harness`] with at most `exchanges` code exchanges at once.
fn harness_n(mode: Mode, exchanges: usize) -> H {
    harness_with(mode, exchanges, "")
}

/// The UI's default scopes in the harness: no `openid`, so no ID token.
const NO_OPENID: &str = "[\"lanternfish-api\"]";
/// With `openid`: a nonce is sent and an ID token required (D39).
const OPENID: &str = "[\"openid\", \"lanternfish-api\"]";

/// [`harness_n`] with `extra` appended to `[auth.oidc]`.
fn harness_with(mode: Mode, exchanges: usize, extra: &str) -> H {
    harness_full(mode, exchanges, extra, NO_OPENID)
}

/// Discovery (with an `end_session_endpoint`) and `openid` in `scopes`.
fn harness_openid(extra: &str) -> H {
    harness_full(
        Mode::Discovery {
            methods: Some(vec!["S256"]),
            confirmed: false,
        },
        lanternfish_server::web::DEFAULT_MAX_CONCURRENT_EXCHANGES,
        extra,
        OPENID,
    )
}

/// [`harness_with`] with the UI's `scopes` (a TOML array).
fn harness_full(mode: Mode, exchanges: usize, extra: &str, scopes: &str) -> H {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let srv = TlsServer::start();
    let iss = format!("{}/realms/lf", srv.origin());
    let signer = Signer::rsa(RSA_A, "k1");
    let secret = dir.path().join("ui.secret");
    common::private_file(&secret, &format!("{SECRET}\n"));
    let ca = dir.path().join("ca.pem");
    std::fs::write(&ca, oidc_util::CA_PEM).unwrap();
    let text = oidc_util::config_toml(
        &dir.path().join("data").display().to_string(),
        &iss,
        &format!("ca_file = \"{}\"\n{extra}", ca.display()),
        &ui_toml(&iss, &secret, &mode, scopes),
    );
    let cfg = Config::parse(&text).unwrap();
    cfg.validate().unwrap();
    let o = cfg.auth.oidc.as_ref().unwrap();
    let u = cfg.ui_oidc().unwrap();

    let discovery: Option<DiscoveryCell> = match &mode {
        Mode::Discovery { .. } | Mode::CrossLogout => {
            let (methods, logout) = match &mode {
                Mode::Discovery { methods, .. } => (methods.clone(), format!("{iss}/logout")),
                _ => (Some(vec!["S256"]), CROSS_LOGOUT.to_string()),
            };
            let mut doc = json!({
                "issuer": iss,
                "jwks_uri": format!("{iss}/certs"),
                "authorization_endpoint": format!("{iss}/auth"),
                "token_endpoint": format!("{iss}/token"),
                "end_session_endpoint": logout,
            });
            if let Some(m) = methods {
                doc["code_challenge_methods_supported"] = json!(m);
            }
            srv.route(
                "/realms/lf/.well-known/openid-configuration",
                200,
                &[],
                doc.to_string().into_bytes(),
            );
            srv.route("/realms/lf/certs", 200, &[], jwks(&[&signer]));
            let f = HttpFetch::new(iss.clone(), None, false, Some(oidc_util::CA_PEM.to_vec()));
            f.fetch().unwrap();
            Some(f.discovery())
        }
        Mode::Explicit { .. } => None,
    };
    let clock = Arc::new(ManualClock::new(
        SystemTime::UNIX_EPOCH + Duration::from_secs(T0),
    ));
    let fetch = FakeFetch::serving(jwks(&[&signer]));
    let cache = Arc::new(JwksCache::new(
        CacheConfig {
            refresh_max: Duration::from_secs(3600),
            min_refresh_interval: Duration::from_secs(60),
            max_stale: Duration::from_secs(86_400),
        },
        clock.clone(),
        fetch.clone(),
    ));
    cache.refresh_once().unwrap();
    let flow = Arc::new(CodeFlow::new(u, o, discovery, cache.clone(), clock.clone()).unwrap());
    let auth = Arc::new(OidcAuthenticator::new(
        Settings::from_config(&cfg, o),
        cache.clone(),
        clock.clone(),
        None,
    ));
    let mut ui = lanternfish_server::web::UiConfig::new(PUBLIC).unwrap();
    ui.clock = clock.clone();
    let cf: Arc<dyn lanternfish_server::web::login::CodeFlow> = flow.clone();
    ui.code_flow = Some(cf);
    ui.max_concurrent_exchanges = exchanges;
    let http = HttpConfig {
        ui: Some(ui),
        ..HttpConfig::default()
    };
    let watched = Arc::new(Watched {
        inner: auth.clone(),
        fetch: fetch.clone(),
        waits: AtomicUsize::new(0),
        again: AtomicUsize::new(0),
        release: AtomicBool::new(false),
        at_wait: AtomicBool::new(false),
        begun: AtomicUsize::new(0),
    });
    let answers = Answers::default();
    let app = answers.watch(router(core(clock.clone()), watched.clone(), &http));
    let addr = serve(app);
    H {
        srv,
        iss,
        signer,
        clock,
        fetch,
        cache,
        auth,
        watched,
        answers,
        flow,
        addr,
        _dir: dir,
    }
}

impl H {
    fn now(&self) -> u64 {
        lanternfish_server::clock::Clock::now(self.clock.as_ref())
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    fn claims(&self, sub: &str) -> Value {
        let t = self.now();
        json!({"iss": self.iss, "aud": "lanternfish", "sub": sub,
               "iat": t - 5, "exp": t + 300})
    }

    fn token(&self, sub: &str) -> String {
        self.signer.token(&self.claims(sub))
    }

    /// The token endpoint answers this.
    fn token_endpoint(&self, status: u16, headers: &[(&str, &str)], body: Vec<u8>) {
        // Every ID token the fake provider hands out is swept for (D39).
        if let Ok(v) = serde_json::from_slice::<Value>(&body)
            && let Some(id) = v.get("id_token").and_then(Value::as_str)
            && id.len() >= 40
        {
            ISSUED.with(|i| i.borrow_mut().push(id.to_string()));
        }
        self.srv.route("/realms/lf/token", status, headers, body);
    }

    fn token_answer(&self, v: Value) {
        self.token_endpoint(200, &[], v.to_string().into_bytes());
    }

    /// `GET /login?return_to=…`: the pending cookie and the authorization
    /// URL's parameters.
    fn start(&self, return_to: &str) -> (String, Vec<(String, String)>, Resp) {
        let r = get(
            &self.addr,
            &format!("/login?return_to={}", encode_component(return_to)),
            None,
        );
        assert_eq!(r.status, 303, "{}", r.body);
        let loc = r.header("location").unwrap().to_string();
        let cookie = r.login_cookie().expect("pending cookie");
        (cookie, query_of(&loc), r)
    }

    /// A callback sending `cookie` (`name=value`, or a whole jar header).
    fn callback(&self, cookie: Option<&str>, query: &str) -> Resp {
        let path = format!("/auth/callback?{query}");
        match cookie {
            Some(c) => req(&self.addr, "GET", &path, &[("Cookie", c)], ""),
            None => req(&self.addr, "GET", &path, &[], ""),
        }
    }

    /// A whole sign-in whose token endpoint returns `access`; the session
    /// cookie.
    fn sign_in(&self, access: &str) -> String {
        self.token_answer(json!({"access_token": access, "token_type": "Bearer"}));
        let (c, q, _) = self.start("/search");
        let r = self.callback(
            Some(&c),
            &format!("code=c-{}&state={}", self.now(), param(&q, "state")),
        );
        assert_eq!(r.status, 303, "{}", r.body);
        r.cookie(SESSION).expect("session cookie")
    }

    fn search(&self, session: &str) -> Resp {
        get(
            &self.addr,
            "/search?q=CRLF_MARKER",
            Some((SESSION, session)),
        )
    }
}

/// A signed-in page names the principal and shows its view.
fn assert_alice(r: &Resp) {
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.body.contains("oidc:alice"), "{}", r.body);
    assert!(r.body.contains("crlf.txt"), "alice's view: {}", r.body);
    assert!(!r.body.contains("oidc:mallory"));
}

fn assert_signed_out(r: &Resp) {
    assert_eq!(r.status, 303, "{}", r.body);
    assert!(
        r.header("location").unwrap().starts_with("/login"),
        "{:?}",
        r.headers
    );
}

// ------------------------------------------------------------------ tests

/// 21, 24 (ID token), 34 (policy), and the sign-out link (OD8).
#[test]
fn code_flow_happy_path() {
    let h = harness(Mode::Discovery {
        methods: Some(vec!["plain", "S256"]),
        confirmed: false,
    });
    let access = h.token("alice");
    // An ID token for another subject, and a refresh token: both dropped.
    let id_token = h.token("mallory");
    h.token_answer(json!({"access_token": access, "token_type": "Bearer",
                          "id_token": id_token, "refresh_token": "rt-0c51",
                          "expires_in": 300}));

    let (cookie, q, r) = h.start("/search?q=CRLF_MARKER");
    // The authorization request (§5.4 start, step 3).
    let loc = r.header("location").unwrap();
    assert!(loc.starts_with(&format!("{}/auth?", h.iss)), "{loc}");
    assert_eq!(param(&q, "response_type"), "code");
    assert_eq!(param(&q, "client_id"), CLIENT);
    assert_eq!(param(&q, "redirect_uri"), format!("{PUBLIC}/auth/callback"));
    assert_eq!(param(&q, "scope"), "lanternfish-api");
    assert_eq!(param(&q, "code_challenge_method"), "S256");
    let state = param(&q, "state").to_string();
    let challenge = param(&q, "code_challenge").to_string();
    assert_eq!(state.len(), 43);
    assert_eq!(challenge.len(), 43);
    let set = r.header("set-cookie").unwrap();
    assert!(
        set.contains("Secure") && set.contains("HttpOnly") && set.contains("SameSite=Lax"),
        "{set}"
    );
    // 34: the policy lists the authorization endpoint's origin, and
    // nothing else beyond 'self'.
    let csp = r.header("content-security-policy").unwrap();
    assert!(
        csp.contains(&format!("form-action 'self' {};", h.srv.origin())),
        "{csp}"
    );

    let cb = h.callback(Some(&cookie), &format!("code=code-a81f&state={state}"));
    assert_eq!(cb.status, 303, "{}", cb.body);
    assert_eq!(cb.header("location"), Some("/search?q=CRLF_MARKER"));
    let session = cb.cookie(SESSION).unwrap();
    assert_eq!(cookie.split('=').next(), Some(login_name(&state).as_str()));
    assert!(
        cb.set_cookies()
            .contains(&cleared(&login_name(&state)).as_str()),
        "pending cookie cleared: {:?}",
        cb.headers
    );

    // The token request: the verifier of the challenge, the exact
    // redirect_uri, client_secret_basic.
    let reqs = h.srv.requests();
    let (head, body) = reqs
        .iter()
        .find(|(hd, _)| hd.starts_with("POST /realms/lf/token "))
        .expect("token request");
    let form = decode_query(std::str::from_utf8(body).unwrap()).unwrap();
    assert_eq!(param(&form, "grant_type"), "authorization_code");
    assert_eq!(param(&form, "code"), "code-a81f");
    assert_eq!(
        param(&form, "redirect_uri"),
        format!("{PUBLIC}/auth/callback")
    );
    assert_eq!(s256(param(&form, "code_verifier")), challenge);
    assert!(!form.iter().any(|(k, _)| k == "client_secret"));
    let want = format!("authorization: {}", basic_auth(CLIENT, SECRET));
    assert!(
        head.to_ascii_lowercase()
            .contains(&want.to_ascii_lowercase()),
        "{head}"
    );

    // The session's principal is the bearer path's for the same token,
    // not the ID token's subject (24).
    let bearer = h
        .auth
        .authenticate_header(Some(&format!("Bearer {access}")))
        .unwrap();
    assert_eq!(bearer.id.as_str(), "oidc:alice");
    let page = h.search(&session);
    assert_alice(&page);

    // Sign-out: local, with the provider's sign-out link.
    let csrf = page
        .body
        .split("name=\"csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_string();
    let out = req(
        &h.addr,
        "POST",
        "/logout",
        &[
            ("Cookie", &format!("{SESSION}={session}")),
            ("Origin", PUBLIC),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        &format!("csrf={csrf}"),
    );
    assert_eq!(out.status, 303, "{}", out.body);
    let gone = get(&h.addr, "/login?signed_out=1", None);
    assert!(
        gone.body.contains(&format!(
            "href=\"{}/logout?client_id={CLIENT}&amp;post_logout_redirect_uri={}\"",
            h.iss,
            encode_component(&format!("{PUBLIC}/login?signed_out=1"))
        )),
        "{}",
        gone.body
    );
    assert_signed_out(&h.search(&session));
    let c = h.flow.counters.snapshot();
    assert!(c.contains(&("ok", 1)), "{c:?}");

    // B4 (web UI LOW): a return URL with `lines=` gets its
    // `#L` fragment back on the callback's redirect.
    let back = "/file?repo=fixtures%2Falpha&path=README.md&lines=4-19";
    let (cookie, q, _) = h.start(back);
    let cb = h.callback(
        Some(&cookie),
        &format!("code=code-b4&state={}", param(&q, "state")),
    );
    assert_eq!(cb.status, 303, "{}", cb.body);
    assert_eq!(cb.header("location"), Some(format!("{back}#L4").as_str()));
}

/// 22: every refusal is the same page; `token_type` is case-insensitive.
///
/// Restated for one pending cookie per sign-in (D36): every refusal has
/// the same status, body and headers, except that its one `Set-Cookie`
/// clears the pending-cookie name the request's own `state` gives (the
/// first `state` sent, or the empty string). That name is a function of
/// what the caller sent, never of which check failed or of what the
/// server holds.
#[test]
fn every_refusal_is_one_page() {
    // One code exchange at a time, so the bound-full refusal is reachable.
    let h = harness_n(
        Mode::Explicit {
            cross_authorize: false,
        },
        1,
    );
    // (what, the first `state` sent, the answer)
    let mut pages: Vec<(String, String, Resp)> = Vec::new();
    let mut fail = |what: &str, state: &str, r: Resp| {
        assert_eq!(r.status, 400, "{what}: {}", r.body);
        assert!(r.cookie(SESSION).is_none(), "{what}");
        pages.push((what.to_string(), state.to_string(), r));
    };
    let attempt = |h: &H| -> (String, String) {
        let (c, q, _) = h.start("/search");
        (c, param(&q, "state").to_string())
    };

    // No pending cookie; a wrong state; a replayed callback.
    let (_, s) = attempt(&h);
    fail(
        "no cookie",
        &s,
        h.callback(None, &format!("code=x&state={s}")),
    );
    let (c, _) = attempt(&h);
    let (_, other) = attempt(&h);
    fail(
        "wrong state",
        &other,
        h.callback(Some(&c), &format!("code=x&state={other}")),
    );
    // A cookie of the right name planted with another sign-in's id: the
    // entry's own state does not match, so it is left alone.
    let (c1, s1) = attempt(&h);
    let (_, s2) = attempt(&h);
    let id1 = c1.split_once('=').unwrap().1;
    fail(
        "planted cookie",
        &s2,
        h.callback(
            Some(&format!("{}={id1}", login_name(&s2))),
            &format!("code=x&state={s2}"),
        ),
    );
    h.token_answer(json!({"access_token": h.token("alice"), "token_type": "bearer"}));
    let ok = h.callback(Some(&c1), &format!("code=x&state={s1}"));
    assert_eq!(
        ok.status, 303,
        "lower-case bearer; the planted cookie left this entry: {}",
        ok.body
    );
    fail(
        "replayed",
        &s1,
        h.callback(Some(&c1), &format!("code=x&state={s1}")),
    );
    // No state at all; an empty state.
    let (c, _) = attempt(&h);
    fail("no state", "", h.callback(Some(&c), "code=x"));
    fail("empty state", "", h.callback(Some(&c), "code=x&state="));
    // A state that is right but sent twice is not guessed at.
    let (c, s) = attempt(&h);
    fail(
        "duplicate state",
        &s,
        h.callback(Some(&c), &format!("code=x&state={s}&state={s}")),
    );
    // The provider's error; its text is never rendered. Sent again, the
    // entry is gone (`no_pending`), and the answer is byte for byte the
    // same.
    let (c, s) = attempt(&h);
    let q = format!(
        "error=access_denied&error_description=%3Cscript%3Ealert(1)%3C%2Fscript%3E&state={s}"
    );
    let e = h.callback(Some(&c), &q);
    assert!(!e.body.contains("alert(1)"));
    let again = h.callback(Some(&c), &q);
    let strip = |r: &Resp| -> Vec<(String, String)> {
        r.headers
            .iter()
            .filter(|(k, _)| !k.eq_ignore_ascii_case("date"))
            .cloned()
            .collect()
    };
    assert_eq!(strip(&e), strip(&again), "idp_error vs no_pending: headers");
    assert_eq!(e.body, again.body);
    fail("idp error", &s, e);
    fail("idp error again", &s, again);

    // The token endpoint: 400, 302, oversize, malformed JSON.
    type Case<'a> = (&'a str, u16, Vec<(&'a str, &'a str)>, Vec<u8>);
    let cases: Vec<Case> = vec![
        (
            "token 400",
            400,
            vec![],
            b"{\"error\":\"invalid_grant\"}".to_vec(),
        ),
        (
            "token 302",
            302,
            vec![("Location", "/realms/lf/token2")],
            vec![],
        ),
        (
            "token oversize",
            200,
            vec![],
            format!(
                "{{\"access_token\":\"{}\",\"token_type\":\"Bearer\",\"pad\":\"{}\"}}",
                h.token("alice"),
                "p".repeat(70 * 1024)
            )
            .into_bytes(),
        ),
        (
            "duplicate members",
            200,
            vec![],
            format!(
                "{{\"access_token\":\"{}\",\"access_token\":\"x\",\"token_type\":\"Bearer\"}}",
                h.token("alice")
            )
            .into_bytes(),
        ),
        ("not json", 200, vec![], b"access_token=abc".to_vec()),
    ];
    for (what, st, hd, body) in cases {
        h.token_endpoint(st, &hd, body);
        let (c, s) = attempt(&h);
        fail(what, &s, h.callback(Some(&c), &format!("code=x&state={s}")));
    }
    // Answers the bearer path refuses, or that are not bearer tokens.
    let t = h.now();
    let wrong_aud = h
        .signer
        .token(&json!({"iss": h.iss, "aud": "other", "sub": "alice",
                                           "iat": t - 5, "exp": t + 300}));
    let expired = h
        .signer
        .token(&json!({"iss": h.iss, "aud": "lanternfish", "sub": "alice",
                                         "iat": t - 4000, "exp": t - 3600}));
    let spaced = format!("{} x", h.token("alice"));
    for (what, v) in [
        (
            "token_type mac",
            json!({"access_token": h.token("alice"), "token_type": "mac"}),
        ),
        ("no token_type", json!({"access_token": h.token("alice")})),
        (
            "opaque",
            json!({"access_token": "opaque-0b3c", "token_type": "Bearer"}),
        ),
        (
            "wrong audience",
            json!({"access_token": wrong_aud, "token_type": "Bearer"}),
        ),
        (
            "expired",
            json!({"access_token": expired, "token_type": "Bearer"}),
        ),
        (
            "space",
            json!({"access_token": spaced, "token_type": "Bearer"}),
        ),
    ] {
        h.token_answer(v);
        let (c, s) = attempt(&h);
        fail(what, &s, h.callback(Some(&c), &format!("code=x&state={s}")));
    }

    // The exchange bound is full (M1): one genuine callback hangs at the
    // provider, and a second one is refused at once like any other.
    h.token_answer(json!({"access_token": h.token("alice"), "token_type": "Bearer"}));
    h.srv.hold("/realms/lf/token", true);
    let posts = || {
        h.srv
            .requests()
            .iter()
            .filter(|(hd, _)| hd.starts_with("POST /realms/lf/token "))
            .count()
    };
    let before = posts();
    let (c, s) = attempt(&h);
    let (addr, q) = (h.addr.clone(), format!("/auth/callback?code=x&state={s}"));
    let hung = std::thread::spawn(move || req(&addr, "GET", &q, &[("Cookie", &c)], ""));
    let t0 = Instant::now();
    while posts() == before {
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "token request started"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let (c, s) = attempt(&h);
    let busy = h.callback(Some(&c), &format!("code=x&state={s}"));
    // The entry was consumed and its cookie cleared (the one-page rule):
    // a reload fails too; "Try again" starts a new sign-in.
    let reload = h.callback(Some(&c), &format!("code=x&state={s}"));
    h.srv.hold("/realms/lf/token", false);
    assert_eq!(
        hung.join().unwrap().status,
        303,
        "the held exchange completes"
    );
    fail("exchange bound full", &s, busy);
    fail("reload after bound full", &s, reload);
    assert_eq!(h.flow.counters.bound_full.load(Ordering::Relaxed), 1);

    // One page: status, body and every header but `Date` and the one
    // `Set-Cookie`, which clears exactly the name of the state sent. No
    // refusal here sets the marker (D39 review: a forged callback sets
    // nothing).
    let rest = |r: &Resp| -> Vec<(String, String)> {
        r.headers
            .iter()
            .filter(|(k, _)| {
                !k.eq_ignore_ascii_case("date") && !k.eq_ignore_ascii_case("set-cookie")
            })
            .cloned()
            .collect()
    };
    let first = &pages[0].2;
    for (what, state, p) in &pages {
        assert_eq!(p.body, first.body, "{what}: a different failure page");
        assert_eq!(rest(p), rest(first), "{what}: different headers");
        assert_eq!(
            p.set_cookies(),
            vec![cleared(&login_name(state)).as_str()],
            "{what}"
        );
    }
    assert!(first.body.contains("Sign-in did not complete"));
    assert!(first.body.contains("href=\"/login\""));
    let c = h.flow.counters.snapshot();
    for (o, n) in [
        // lower-case bearer, the held exchange
        ("ok", 2),
        // no cookie, wrong state, replayed, no state, empty state,
        // duplicate state, the idp error sent again, the reload
        ("no_pending", 8),
        // the planted cookie
        ("state", 1),
        ("idp_error", 1),
        // five token endpoint failures, two token_type ones, bound full
        ("exchange", 8),
        ("token_refused", 4),
    ] {
        assert!(c.contains(&(o, n)), "{o}: {c:?}");
    }
}

/// D36 (M2): two sign-ins started in one browser both complete, in either
/// order, each to its own return URL.
#[test]
fn two_sign_ins_in_one_browser_complete_in_any_order() {
    let h = harness(Mode::Explicit {
        cross_authorize: false,
    });
    for b_first in [true, false] {
        let mut jar = Jar::default();
        let mut start = |to: &str| {
            let r = jar.get(
                &h.addr,
                &format!("/login?return_to={}", encode_component(to)),
            );
            assert_eq!(r.status, 303, "{}", r.body);
            param(&query_of(r.header("location").unwrap()), "state").to_string()
        };
        let a = start("/search?q=a");
        let b = start("/search?q=b");
        assert_eq!(jar.names(LOGIN), 2, "one pending cookie per sign-in");
        let order = if b_first {
            [(b, "/search?q=b"), (a, "/search?q=a")]
        } else {
            [(a, "/search?q=a"), (b, "/search?q=b")]
        };
        for (state, to) in order {
            h.token_answer(json!({"access_token": h.token("alice"), "token_type": "Bearer"}));
            let r = jar.get(&h.addr, &format!("/auth/callback?code=c&state={state}"));
            assert_eq!(r.status, 303, "b_first={b_first}: {}", r.body);
            assert_eq!(r.header("location"), Some(to));
            assert_alice(&h.search(&r.cookie(SESSION).unwrap()));
        }
        assert_eq!(jar.names(LOGIN), 0, "both pending cookies cleared");
    }
    let c = h.flow.counters.snapshot();
    assert!(c.contains(&("ok", 4)), "{c:?}");
}

/// D36 (M2): a callback with a wrong or stale `state` neither consumes nor
/// extends another sign-in's pending login, and both get the same answer.
#[test]
fn a_wrong_state_leaves_other_sign_ins_alone() {
    let h = harness(Mode::Explicit {
        cross_authorize: false,
    });
    let mut jar = Jar::default();
    let r = jar.get(&h.addr, "/login");
    let a = param(&query_of(r.header("location").unwrap()), "state").to_string();
    // A completed sign-in's state (stale), and one never issued.
    let (stale_c, stale_q, _) = h.start("/search");
    let stale = param(&stale_q, "state").to_string();
    h.token_answer(json!({"access_token": h.token("alice"), "token_type": "Bearer"}));
    assert_eq!(
        h.callback(Some(&stale_c), &format!("code=x&state={stale}"))
            .status,
        303
    );
    h.clock.advance(Duration::from_secs(500));
    let bogus = "A".repeat(43);
    for s in [&stale, &bogus] {
        let r = jar.get(&h.addr, &format!("/auth/callback?code=x&state={s}"));
        assert_eq!(r.status, 400, "{}", r.body);
        assert_eq!(r.set_cookies(), vec![cleared(&login_name(s)).as_str()]);
    }
    assert_eq!(jar.names(LOGIN), 1, "the other sign-in's cookie is kept");
    // Not consumed: the genuine callback still completes.
    h.token_answer(json!({"access_token": h.token("alice"), "token_type": "Bearer"}));
    let r = jar.get(&h.addr, &format!("/auth/callback?code=x&state={a}"));
    assert_eq!(r.status, 303, "{}", r.body);

    // Not extended: refused callbacks at +500 s do not keep an entry past
    // its 600 s.
    let mut jar = Jar::default();
    let r = jar.get(&h.addr, "/login");
    let b = param(&query_of(r.header("location").unwrap()), "state").to_string();
    h.clock.advance(Duration::from_secs(500));
    assert_eq!(
        jar.get(&h.addr, &format!("/auth/callback?code=x&state={bogus}"))
            .status,
        400
    );
    h.clock.advance(Duration::from_secs(101));
    h.token_answer(json!({"access_token": h.token("alice"), "token_type": "Bearer"}));
    let r = jar.get(&h.addr, &format!("/auth/callback?code=x&state={b}"));
    assert_eq!(r.status, 400, "expired at 600 s: {}", r.body);
}

/// D36 (M2): one browser keeps at most 4 pending sign-ins; a fifth drops
/// the oldest (its cookie and its entry), and the rest still complete.
#[test]
fn pending_cookies_per_browser_are_capped() {
    let h = harness(Mode::Explicit {
        cross_authorize: false,
    });
    let mut jar = Jar::default();
    let mut states = Vec::new();
    for i in 0..5 {
        h.clock.advance(Duration::from_secs(1));
        let r = jar.get(&h.addr, &format!("/login?return_to=%2Fsearch%3Fq%3D{i}"));
        assert_eq!(r.status, 303);
        assert!(r.set_cookies().len() <= 2, "{:?}", r.headers);
        states.push(param(&query_of(r.header("location").unwrap()), "state").to_string());
        assert_eq!(jar.names(LOGIN), (i + 1).min(4));
    }
    // A stale cookie of an unknown id is dropped at the next start.
    jar.0.push((login_name("gone"), "Zm9v".into()));
    let r = jar.get(&h.addr, "/login");
    assert!(
        r.set_cookies()
            .contains(&cleared(&login_name("gone")).as_str()),
        "{:?}",
        r.headers
    );
    let last = param(&query_of(r.header("location").unwrap()), "state").to_string();
    states.push(last);
    assert_eq!(jar.names(LOGIN), 4);
    // The two oldest were dropped; the four newest complete.
    for (i, s) in states.iter().enumerate() {
        h.token_answer(json!({"access_token": h.token("alice"), "token_type": "Bearer"}));
        let r = jar.get(&h.addr, &format!("/auth/callback?code=x&state={s}"));
        let want = if i < 2 { 400 } else { 303 };
        assert_eq!(r.status, want, "sign-in {i}: {}", r.body);
    }
}

/// D36 (M3): sign-out stays local, but the next sign-in from that browser
/// sends `prompt=login` until a sign-in completes; Back after sign-out
/// goes through that prompt. An expired session without a sign-out still
/// signs in silently (OD18). The provider sign-out link carries
/// `client_id` and the fixed return address, whatever the request says.
#[test]
fn sign_out_forces_a_fresh_login() {
    let h = harness(Mode::Discovery {
        methods: Some(vec!["S256"]),
        confirmed: false,
    });
    let marker = "__Host-lf_signed_out";
    // The search box submitted signed out: /search → /login → provider.
    let to_provider = |jar: &mut Jar| -> Vec<(String, String)> {
        let a = jar.get(&h.addr, "/search?q=CRLF_MARKER&refs=");
        assert_signed_out(&a);
        let b = jar.get(&h.addr, a.header("location").unwrap());
        assert_eq!(b.status, 303, "{}", b.body);
        let loc = b.header("location").unwrap();
        assert!(loc.starts_with(&format!("{}/auth?", h.iss)), "{loc}");
        query_of(loc)
    };
    let prompt = |q: &[(String, String)]| {
        q.iter()
            .find(|(k, _)| k == "prompt")
            .map(|(_, v)| v.clone())
    };
    let finish = |jar: &mut Jar, q: &[(String, String)]| -> Resp {
        h.token_answer(json!({"access_token": h.token("alice"), "token_type": "Bearer"}));
        let r = jar.get(
            &h.addr,
            &format!("/auth/callback?code=x&state={}", param(q, "state")),
        );
        assert_eq!(r.status, 303, "{}", r.body);
        r
    };
    let mut jar = Jar::default();
    let q = to_provider(&mut jar);
    assert_eq!(prompt(&q), None, "a first sign-in is silent");
    finish(&mut jar, &q);
    let page = jar.get(&h.addr, "/search?q=CRLF_MARKER");
    assert_alice(&page);

    // Sign out.
    let csrf = page
        .body
        .split("name=\"csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_string();
    let out = req(
        &h.addr,
        "POST",
        "/logout",
        &[
            ("Cookie", &jar.header()),
            ("Origin", PUBLIC),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        &format!("csrf={csrf}"),
    );
    assert_eq!(out.status, 303, "{}", out.body);
    let set = format!("{marker}=1; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=86400");
    assert!(
        out.set_cookies().contains(&set.as_str()),
        "{:?}",
        out.headers
    );
    jar.apply(&out);
    // Without a live session the answer, marker included, is the same.
    let again = req(
        &h.addr,
        "POST",
        "/logout",
        &[
            ("Origin", PUBLIC),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        "csrf=x",
    );
    assert_eq!(again.status, 303);
    // The logout-ticket cookie (D39) has a fresh random value each time,
    // in both answers; everything else is byte for byte the same.
    let masked = |r: &Resp| -> Vec<String> {
        r.set_cookies()
            .iter()
            .map(|c| match c.strip_prefix("__Host-lf_logout=") {
                Some(rest) => format!("__Host-lf_logout=*{}", &rest[43..]),
                None => c.to_string(),
            })
            .collect()
    };
    assert_eq!(masked(&again), masked(&out));
    assert!(
        masked(&out).contains(
            &"__Host-lf_logout=*; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=600".to_string()
        ),
        "{:?}",
        out.headers
    );

    // The provider sign-out link: client_id and the fixed return address;
    // nothing from the request reaches it.
    let gone = jar.get(
        &h.addr,
        "/login?signed_out=1&post_logout_redirect_uri=https%3A%2F%2Fevil.test%2F&return_to=%2F%2Fevil.test",
    );
    let want = format!(
        "href=\"{}/logout?client_id={CLIENT}&amp;post_logout_redirect_uri={}\"",
        h.iss,
        encode_component(&format!("{PUBLIC}/login?signed_out=1"))
    );
    assert!(gone.body.contains(&want), "{}", gone.body);
    assert!(!gone.body.contains("evil"), "{}", gone.body);

    // Back: the page is fetched again, and the provider is asked to prompt.
    let q = to_provider(&mut jar);
    assert_eq!(prompt(&q).as_deref(), Some("login"));
    // A refused callback keeps the marker: the retry still prompts.
    let r = jar.get(
        &h.addr,
        &format!("/auth/callback?code=x&state={}", "A".repeat(43)),
    );
    assert_eq!(r.status, 400);
    assert_eq!(jar.names(marker), 1);
    let q = to_provider(&mut jar);
    assert_eq!(prompt(&q).as_deref(), Some("login"));
    // A completed sign-in clears it.
    let done = finish(&mut jar, &q);
    assert!(
        done.set_cookies().contains(&cleared(marker).as_str()),
        "{:?}",
        done.headers
    );
    assert_eq!(jar.names(marker), 0);

    // OD18: the token expires, the search box is submitted, and the chain
    // to the provider is silent again.
    h.clock.advance(Duration::from_secs(400));
    let q = to_provider(&mut jar);
    assert_eq!(prompt(&q), None);
}

/// 22 (start): without `S256` in discovery and without
/// `pkce_s256_confirmed`, no flow starts; nothing is stored or set.
#[test]
fn pkce_s256_is_required_at_start() {
    for methods in [None, Some(vec!["plain"])] {
        let h = harness(Mode::Discovery {
            methods,
            confirmed: false,
        });
        let r = get(&h.addr, "/login", None);
        assert_eq!(r.status, 503, "{}", r.body);
        assert!(r.header("location").is_none());
        assert!(r.cookies().is_empty(), "{:?}", r.headers);
        assert!(r.body.contains("Sign-in unavailable"));
        // And the policy names no provider origin.
        let csp = r.header("content-security-policy").unwrap();
        assert!(csp.contains("form-action 'self';"), "{csp}");
        assert!(h.flow.counters.snapshot().contains(&("unavailable", 1)));
    }
    let h = harness(Mode::Discovery {
        methods: None,
        confirmed: true,
    });
    assert_eq!(get(&h.addr, "/login", None).status, 303);
}

/// 23: the session ends on the next request when the token passes `exp`,
/// when its key leaves the set, and when the set goes stale.
#[test]
fn session_ends_with_its_token() {
    let h = harness(Mode::Explicit {
        cross_authorize: false,
    });
    // exp (+ 60 s leeway).
    let s = h.sign_in(&h.token("alice"));
    assert_alice(&h.search(&s));
    h.clock.advance(Duration::from_secs(400));
    assert_signed_out(&h.search(&s));

    // The key is withdrawn.
    let s = h.sign_in(&h.token("alice"));
    assert_alice(&h.search(&s));
    h.fetch.set(Some(jwks(&[&Signer::rsa(RSA_B, "k2")])));
    h.cache.refresh_once().unwrap();
    assert_signed_out(&h.search(&s));

    // The key set goes stale (the fetch now fails).
    h.fetch.set(Some(jwks(&[&h.signer])));
    h.cache.refresh_once().unwrap();
    let t = h.now();
    let long = h
        .signer
        .token(&json!({"iss": h.iss, "aud": "lanternfish", "sub": "alice",
                                      "iat": t - 5, "exp": t + 200_000}));
    let s = h.sign_in(&long);
    assert_alice(&h.search(&s));
    h.fetch.set(None);
    h.clock.advance(Duration::from_secs(86_401));
    assert!(h.cache.refresh_once().is_err());
    assert_signed_out(&h.search(&s));
}

/// The daemon's refresher thread on `cache` for the life of the value.
struct Refresher(Arc<JwksCache>, Option<std::thread::JoinHandle<()>>);

impl Refresher {
    fn start(cache: &Arc<JwksCache>) -> Refresher {
        let h = lanternfish_daemon::oidc::jwks::spawn(cache.clone(), Box::new(|_| {})).unwrap();
        Refresher(cache.clone(), Some(h))
    }
}

impl Drop for Refresher {
    fn drop(&mut self) {
        self.0.stop();
        if let Some(h) = self.1.take() {
            let _ = h.join();
        }
    }
}

/// L1 of `docs/status/oidc-second-idp.md`: the provider starts signing with
/// a new key (Dex rotates on a timer and on restart). The first sign-in
/// afterwards completes: the callback's unknown `kid` triggers the one
/// key-set refetch and the token is verified once more.
#[test]
fn rotation_then_first_sign_in_succeeds() {
    let h = harness(Mode::Explicit {
        cross_authorize: false,
    });
    let _r = Refresher::start(&h.cache);
    let k2 = Signer::rsa(RSA_B, "k2");
    h.fetch.set(Some(jwks(&[&h.signer, &k2])));
    let before = h.fetch.calls();
    let s = h.sign_in(&k2.token(&h.claims("alice")));
    assert_alice(&h.search(&s));
    assert_eq!(h.fetch.calls(), before + 1, "exactly one refetch");
    let c = h.flow.counters.snapshot();
    assert!(
        c.contains(&("ok", 1)) && c.contains(&("token_refused", 0)),
        "{c:?}"
    );
}

/// A `search_code` call with `token`: its status.
fn tool_call(addr: &str, token: &str) -> u16 {
    req(
        addr,
        "POST",
        "/v1/tools/search_code",
        &[
            ("Authorization", &format!("Bearer {token}")),
            ("Content-Type", "application/json"),
        ],
        r#"{"query": "CRLF_MARKER", "k": 1}"#,
    )
    .status
}

/// L1 for agents: the bearer path had the same first-call refusal after a
/// rotation; the first call after it now succeeds, with one refetch.
#[test]
fn rotation_then_first_agent_call_succeeds() {
    let h = harness(Mode::Explicit {
        cross_authorize: false,
    });
    let _r = Refresher::start(&h.cache);
    assert_eq!(tool_call(&h.addr, &h.token("alice")), 200);
    let k2 = Signer::rsa(RSA_B, "k2");
    h.fetch.set(Some(jwks(&[&h.signer, &k2])));
    let before = h.fetch.calls();
    assert_eq!(tool_call(&h.addr, &k2.token(&h.claims("alice"))), 200);
    assert_eq!(h.fetch.calls(), before + 1);
}

/// L1 limits: an unknown `kid` that is still unknown after the refetch is
/// refused (the same page); a flood of random `kid`s causes at most one
/// refetch per `jwks_min_refresh_interval_s` (60 s here, on the test
/// clock) and is refused at once once none is pending; a valid sign-in
/// during the flood is not delayed.
#[test]
fn unknown_kids_cause_one_refetch_per_interval() {
    let h = harness(Mode::Explicit {
        cross_authorize: false,
    });
    let _r = Refresher::start(&h.cache);
    let _u = Unhold(h.fetch.clone());
    let stranger = Signer::rsa(RSA_B, "never-served");
    let before = h.fetch.calls();

    // Still unknown after the one refetch: refused, the fixed page.
    h.token_answer(json!({"access_token": stranger.token(&h.claims("alice")),
                          "token_type": "Bearer"}));
    let (c, q, _) = h.start("/search");
    h.watched.hold_until_asked();
    let t = Ticks::start();
    let r = h.callback(Some(&c), &format!("code=c-x&state={}", param(&q, "state")));
    let took = t.elapsed();
    assert!(took < KEY_REFETCH_WAIT + Duration::from_secs(1), "{took:?}");
    assert_eq!(r.status, 400, "{}", r.body);
    assert!(r.cookie(SESSION).is_none());
    assert_eq!(h.watched.waits(), 1, "waited for the refetch");
    assert_eq!(h.watched.again(), 1, "the refetch ended the wait");
    assert_eq!(h.fetch.calls(), before + 1, "one refetch");
    assert!(h.flow.counters.snapshot().contains(&("token_refused", 1)));

    // A flood of random kids within the interval: no further fetch, and
    // each refusal is immediate (nothing pending to wait for).
    h.answers.take("", 0);
    let t = Ticks::start();
    let addr = h.addr.clone();
    let iss = h.iss.clone();
    let now = h.now();
    let flood: Vec<_> = (0..40)
        .map(|i| {
            let addr = addr.clone();
            let tok = Signer::rsa(RSA_B, &format!("rnd-{i}"))
                .token(&json!({"iss": iss, "aud": "lanternfish", "sub": "mallory",
                        "iat": now - 5, "exp": now + 300}));
            std::thread::spawn(move || tool_call(&addr, &tok))
        })
        .collect();
    // A valid sign-in (known key) meanwhile.
    let s = h.sign_in(&h.token("alice"));
    for f in flood {
        assert_eq!(f.join().unwrap(), 401);
    }
    let valid = t.elapsed();
    // No refusal of the flood waited, for the keys or for anything else, so
    // none could hold up the sign-in. The measure for one that blocks its
    // thread is the refusal of a known key's forged signature.
    assert_eq!(h.watched.waits(), 1, "a refusal of the flood waited");
    let unknown = h.answers.take("/v1/tools/search_code", 401);
    assert_eq!(unknown.len(), 40);
    let forged = Signer::rsa(RSA_B, "k1").token(&h.claims("alice"));
    for _ in 0..20 {
        assert_eq!(tool_call(&h.addr, &forged), 401);
    }
    assert_at_once(&unknown, &h.answers.take("/v1/tools/search_code", 401));
    assert!(
        valid < Duration::from_secs(2),
        "flood and sign-in: {valid:?}"
    );
    assert_alice(&h.search(&s));
    assert_eq!(
        h.fetch.calls(),
        before + 1,
        "no refetch within the interval"
    );

    // After the interval, one more refetch for the whole next flood.
    h.clock.advance(Duration::from_secs(61));
    let flood: Vec<_> = (0..20)
        .map(|i| {
            let addr = addr.clone();
            let now = h.now();
            let tok = Signer::rsa(RSA_B, &format!("rnd2-{i}"))
                .token(&json!({"iss": iss, "aud": "lanternfish", "sub": "mallory",
                        "iat": now - 5, "exp": now + 300}));
            std::thread::spawn(move || tool_call(&addr, &tok))
        })
        .collect();
    for f in flood {
        assert_eq!(f.join().unwrap(), 401);
    }
    assert_eq!(
        h.fetch.calls(),
        before + 2,
        "one refetch for the second flood"
    );
}

/// L1 limits: a key-set refetch that fails gives the same refusal, at
/// once (the failed fetch ends the wait), with one fetch attempted.
#[test]
fn a_failed_refetch_gives_the_same_refusal() {
    let h = harness(Mode::Explicit {
        cross_authorize: false,
    });
    let _r = Refresher::start(&h.cache);
    let _u = Unhold(h.fetch.clone());
    let k2 = Signer::rsa(RSA_B, "k2");
    h.fetch.set(None);
    let before = h.fetch.calls();
    h.token_answer(json!({"access_token": k2.token(&h.claims("alice")),
                          "token_type": "Bearer"}));
    let (c, q, _) = h.start("/search");
    h.watched.hold_until_asked();
    let t = Ticks::start();
    let r = h.callback(Some(&c), &format!("code=c-f&state={}", param(&q, "state")));
    let took = t.elapsed();
    assert!(took < KEY_REFETCH_WAIT, "{took:?}");
    assert_eq!(r.status, 400, "{}", r.body);
    assert!(r.cookie(SESSION).is_none());
    assert_eq!(h.watched.waits(), 1, "waited for the refetch");
    assert_eq!(h.watched.again(), 1, "the failed fetch ended the wait");
    assert_eq!(h.fetch.calls(), before + 1);
    assert!(h.flow.counters.snapshot().contains(&("token_refused", 1)));
    // The same token as an agent: 401, at once (the interval has not
    // passed, nothing is pending).
    h.answers.take("", 0);
    let token = k2.token(&h.claims("alice"));
    // Each request is timed as a whole too, and there are three: the refused
    // sign-in, or a refusal here, may leave a task that blocks the runtime,
    // and that shows in the next request.
    for _ in 0..3 {
        let t = Ticks::start();
        assert_eq!(tool_call(&h.addr, &token), 401);
        let took = t.elapsed();
        assert!(took < Duration::from_millis(500), "{took:?}");
    }
    assert_eq!(h.watched.waits(), 1, "waited with nothing pending");
    let refused = h.answers.take("/v1/tools/search_code", 401);
    assert_eq!(refused.len(), 3);
    assert_none_blocked(&refused);
    assert_eq!(h.fetch.calls(), before + 1);
}

/// L1 limits: a slow key-set fetch is waited for at most
/// `KEY_REFETCH_WAIT`, then the sign-in fails with the same page; the wait
/// does not hold the exchange slot (one slot here: another sign-in runs
/// meanwhile).
#[test]
fn a_slow_refetch_is_waited_for_bounded_and_holds_no_exchange_slot() {
    let h = harness_n(
        Mode::Explicit {
            cross_authorize: false,
        },
        1,
    );
    let _r = Refresher::start(&h.cache);
    let _u = Unhold(h.fetch.clone());
    let k2 = Signer::rsa(RSA_B, "k2");
    h.fetch.set(Some(jwks(&[&h.signer, &k2])));
    // The fetch does not answer before the test ends.
    h.fetch.hold.store(true, Ordering::SeqCst);
    // Other sign-ins are made at the start of the wait and all through it. If
    // the machine stood still for a whole wait, none fell into it, and the
    // slot during the wait has not been looked at: then once more.
    let looked = (0..5).any(|i| sign_ins_during_a_wait(&h, &k2, i) > 0);
    assert!(looked, "no sign-in was done while a callback waited");
    assert_eq!(h.watched.again(), 0);
}

/// One callback with a key that `h` does not know, while the key-set fetch is
/// held (the `nth` such callback, from 0), and sign-ins with a known key
/// meanwhile. It waits [`KEY_REFETCH_WAIT`] and is refused; each of the others
/// succeeds. Returns how many began and ended during the wait.
fn sign_ins_during_a_wait(h: &H, k2: &Signer, nth: usize) -> usize {
    let sign_in = || {
        let t = Ticks::start();
        let s = h.sign_in(&h.token("alice"));
        assert_alice(&h.search(&s));
        let took = t.elapsed();
        assert!(took < KEY_REFETCH_WAIT + Duration::from_secs(1), "{took:?}");
    };
    // The callback stays at the start of its wait until the first of the
    // others is done, however long that takes: the slot cannot have come
    // free by the wait running out.
    h.watched.at_wait.store(true, Ordering::SeqCst);

    h.token_answer(json!({"access_token": k2.token(&h.claims("alice")),
                          "token_type": "Bearer"}));
    let (c, q, _) = h.start("/search");
    let addr = h.addr.clone();
    let query = format!("code=c-slow&state={}", param(&q, "state"));
    let ticks = Arc::new(Ticks::start());
    let count = ticks.clone();
    let slow = std::thread::spawn(move || {
        let r = req(
            &addr,
            "GET",
            &format!("/auth/callback?{query}"),
            &[("Cookie", &c)],
            "",
        );
        (r, Instant::now(), count.elapsed())
    });
    while h.watched.waits() == nth {
        assert!(ticks.elapsed() < Duration::from_secs(30), "never waited");
        std::thread::sleep(Duration::from_millis(5));
    }
    let before = ticks.elapsed();
    // The one exchange slot is free when the callback is about to wait.
    sign_in();
    assert!(!slow.is_finished(), "answered before its wait");
    let (t, from) = (Instant::now(), ticks.elapsed());
    h.watched.at_wait.store(false, Ordering::SeqCst);
    // And it stays free while the callback waits: none of the sign-ins is
    // refused for want of it, from the start of the wait to its end.
    let mut during = 0;
    while !slow.is_finished() {
        let begun = h.watched.begun() > nth;
        sign_in();
        if begun && !slow.is_finished() {
            during += 1;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let (r, end, counted) = slow.join().unwrap();
    let (took, counted) = (end - t, counted - from);
    assert_eq!(r.status, 400, "{}", r.body);
    assert!(r.cookie(SESSION).is_none());
    // The answer came with the fetch still held: the wait ran out its own
    // bound, and nothing much came before or after it.
    assert!(took >= KEY_REFETCH_WAIT, "{took:?}");
    assert!(
        before + counted < KEY_REFETCH_WAIT + Duration::from_millis(1500),
        "{before:?} before the wait, {counted:?} from its start"
    );
    during
}

/// 34: with the authorization endpoint on another origin, `form-action`
/// lists that origin (not the token endpoint's), on every UI response; a
/// signed-out GET form submission ends in a 303 to the provider.
#[test]
fn form_action_lists_the_authorization_origin() {
    let h = harness(Mode::Explicit {
        cross_authorize: true,
    });
    let want = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; \
                form-action 'self' https://login.example.test; base-uri 'none'; \
                frame-ancestors 'none'";
    let nav = [
        ("Sec-Fetch-Site", "same-origin"),
        ("Sec-Fetch-Mode", "navigate"),
        ("Sec-Fetch-Dest", "document"),
    ];
    // The search box submitted while signed out.
    let a = req(&h.addr, "GET", "/search?q=CRLF_MARKER&refs=", &nav, "");
    assert_signed_out(&a);
    let b = req(&h.addr, "GET", a.header("location").unwrap(), &nav, "");
    assert_eq!(b.status, 303);
    assert!(
        b.header("location")
            .unwrap()
            .starts_with("https://login.example.test/authorize?"),
        "{:?}",
        b.headers
    );
    let c = get(&h.addr, "/auth/callback?code=x&state=y", None);
    let d = get(&h.addr, "/login?signed_out=1", None);
    for r in [&a, &b, &c, &d] {
        assert_eq!(r.header("content-security-policy"), Some(want));
    }
    assert!(!want.contains(&h.srv.origin()));
}

// ------------------------------------------------ D39: reusable logins

/// A `search_code` call with `token`: the whole answer.
fn tool_resp(addr: &str, token: &str) -> Resp {
    req(
        addr,
        "POST",
        "/v1/tools/search_code",
        &[
            ("Authorization", &format!("Bearer {token}")),
            ("Content-Type", "application/json"),
        ],
        r#"{"query": "CRLF_MARKER", "k": 1}"#,
    )
}

/// Status, body and every header but `Date` and `Set-Cookie`.
fn shape(r: &Resp) -> (u16, String, Vec<(String, String)>) {
    (
        r.status,
        r.body.clone(),
        r.headers
            .iter()
            .filter(|(k, _)| {
                !k.eq_ignore_ascii_case("date") && !k.eq_ignore_ascii_case("set-cookie")
            })
            .cloned()
            .collect(),
    )
}

/// The claims `sub` plus `extra`, for `h`'s issuer.
fn claims_with(h: &H, sub: &str, extra: Value) -> Value {
    let mut c = h.claims(sub);
    for (k, v) in extra.as_object().unwrap() {
        c[k] = v.clone();
    }
    c
}

/// D39: every detection rule refuses on both paths (UI sign-in and agent
/// bearer), with the answer each path gives any other refusal; the
/// counters name the cause; a flood logs one event per cause.
#[test]
fn reusable_login_is_refused_on_both_paths() {
    let h = harness(Mode::Explicit {
        cross_authorize: false,
    });
    // Another refusal of each path, for comparison: an expired token.
    let t = h.now();
    let expired = h
        .signer
        .token(&json!({"iss": h.iss, "aud": "lanternfish", "sub": "alice",
                       "iat": t - 4000, "exp": t - 3600}));
    let refuse_ui = |tok: &str| -> Resp {
        h.token_answer(json!({"access_token": tok, "token_type": "Bearer"}));
        let (c, q, _) = h.start("/search");
        let r = h.callback(Some(&c), &format!("code=x&state={}", param(&q, "state")));
        assert!(r.cookie(SESSION).is_none());
        r
    };
    let ui_other = shape(&refuse_ui(&expired));
    let api_other = shape(&tool_resp(&h.addr, &expired));
    assert_eq!(ui_other.0, 400);
    assert_eq!(api_other.0, 401);

    let cases: Vec<(&str, Value, &str)> = vec![
        ("alice@example.test", json!({}), "contains_at"),
        ("Alice", json!({"email": "alice"}), "equals_email"),
        (
            "alice",
            json!({"preferred_username": "ALICE"}),
            "equals_preferred_username",
        ),
        ("alice", json!({"upn": "alice"}), "equals_upn"),
        (
            "alice",
            json!({"unique_name": "alice"}),
            "equals_unique_name",
        ),
        ("alice", json!({"login": "alice"}), "equals_login"),
        // Okta's access-token shape: `sub` is the login, `uid` the id.
        (
            "alice",
            json!({"uid": "00u1a2b3c4d5e6f7g8h9", "cid": "0oa-ui", "ver": 1}),
            "okta_sub",
        ),
    ];
    for (sub, extra, _) in &cases {
        let tok = h.signer.token(&claims_with(&h, sub, extra.clone()));
        assert_eq!(shape(&refuse_ui(&tok)), ui_other, "{sub} {extra}: UI");
        assert_eq!(
            shape(&tool_resp(&h.addr, &tok)),
            api_other,
            "{sub} {extra}: API"
        );
    }
    let c = &h.auth.counters;
    let reusable = c
        .failures()
        .into_iter()
        .find(|(r, _)| r.as_str() == "reusable_login")
        .unwrap()
        .1;
    assert_eq!(reusable, 2 * cases.len() as u64);
    let by: Vec<(&str, u64)> = c
        .reusable_logins()
        .into_iter()
        .map(|(k, n)| (k.as_str(), n))
        .collect();
    for (_, _, cause) in &cases {
        assert!(by.contains(&(cause, 2)), "{cause}: {by:?}");
    }
    assert!(h.flow.counters.snapshot().contains(&("token_refused", 8)));
    // One event per cause so far; a flood of the same cause adds none.
    assert_eq!(
        c.reusable_logged.load(Ordering::Relaxed),
        cases.len() as u64
    );
    let tok = h.signer.token(&h.claims("mallory@example.test"));
    let flood: Vec<_> = (0..40)
        .map(|_| {
            let (addr, tok) = (h.addr.clone(), tok.clone());
            std::thread::spawn(move || tool_resp(&addr, &tok).status)
        })
        .collect();
    for f in flood {
        assert_eq!(f.join().unwrap(), 401);
    }
    assert_eq!(
        c.reusable_logged.load(Ordering::Relaxed),
        cases.len() as u64
    );
    assert!(
        c.reusable_logins()
            .into_iter()
            .any(|(k, n)| k.as_str() == "contains_at" && n == 42)
    );
    // A session whose token is refused never existed: nothing to sign out.
    assert!(!h.flow.counters.snapshot().contains(&("ok", 1)));
}

/// D39: Keycloak- and Dex-shaped tokens (`docs/status/ui-oidc-live.md`,
/// `oidc-second-idp.md`) still sign in, and the override lets a
/// login-shaped value through, for its own claim only.
#[test]
fn provider_shapes_sign_in_and_the_override_admits_logins() {
    let h = harness(Mode::Explicit {
        cross_authorize: false,
    });
    // Keycloak: a UUID `sub`, the username and e-mail beside it.
    let kc = claims_with(
        &h,
        "3f1c9a52-7d0e-4c1b-9a51-6d2f0e8b4c21",
        json!({"preferred_username": "alice", "email": "alice@example.test",
               "azp": CLIENT, "typ": "Bearer", "auth_time": h.now() - 10}),
    );
    // Dex: an opaque base64url `sub`, `aud` an array with the requester.
    let mut dex = claims_with(
        &h,
        "CiRhMWExYTFhMS0wMDAwLTQwMDAtODAwMC0wMDAwMDAwMDAwMDESBWxvY2Fs",
        json!({"email": "alice@example.test", "email_verified": true, "name": "alice",
               "azp": CLIENT, "at_hash": "x"}),
    );
    dex["aud"] = json!(["lanternfish", CLIENT]);
    for (what, c, id) in [
        ("keycloak", kc, "oidc:3f1c9a52-7d0e-4c1b-9a51-6d2f0e8b4c21"),
        (
            "dex",
            dex,
            "oidc:CiRhMWExYTFhMS0wMDAwLTQwMDAtODAwMC0wMDAwMDAwMDAwMDESBWxvY2Fs",
        ),
    ] {
        let tok = h.signer.token(&c);
        let s = h.sign_in(&tok);
        let page = h.search(&s);
        assert_eq!(page.status, 200, "{what}: {}", page.body);
        assert!(page.body.contains(id), "{what}");
        assert_eq!(tool_call(&h.addr, &tok), 200, "{what}");
    }

    // The override: `principal_claim_is_stable` names the claim.
    let h = harness_with(
        Mode::Explicit {
            cross_authorize: false,
        },
        lanternfish_server::web::DEFAULT_MAX_CONCURRENT_EXCHANGES,
        "principal_claim_is_stable = \"sub\"",
    );
    let svc = h.signer.token(&claims_with(
        &h,
        "svc-build@project.example.test",
        json!({"email": "svc-build@project.example.test"}),
    ));
    assert_eq!(tool_call(&h.addr, &svc), 200);
    // Okta's shape stays refused with the override (D39 review).
    let okta = h.signer.token(&claims_with(
        &h,
        "alice.smith",
        json!({"uid": "00u1a2b3c4d5e6f7g8h9", "cid": "0oa-ui"}),
    ));
    assert_eq!(tool_call(&h.addr, &okta), 401);
    let s = h.sign_in(&svc);
    assert!(
        h.search(&s)
            .body
            .contains("oidc:svc-build@project.example.test")
    );
    assert_eq!(
        h.auth
            .counters
            .reusable_logins()
            .iter()
            .map(|(_, n)| *n)
            .sum::<u64>(),
        1,
        "only the Okta-shaped token"
    );
}

// ------------------------------------- D39: the ID token, for sign-out only

/// ID-token claims for `sub` and `nonce`, issued to the UI client now.
fn id_claims(h: &H, sub: &str, nonce: &str) -> Value {
    let t = h.now();
    json!({"iss": h.iss, "aud": CLIENT, "azp": CLIENT, "sub": sub, "nonce": nonce,
           "iat": t - 5, "exp": t + 300, "auth_time": t - 2})
}

/// One sign-in in `jar`: start it, let `answer` build the token response
/// from the authorization request's `nonce`, complete the callback.
/// Returns the authorization request's parameters and the callback answer.
fn sign_in_jar(
    h: &H,
    jar: &mut Jar,
    answer: impl FnOnce(&str) -> Value,
) -> (Vec<(String, String)>, Resp) {
    let r = jar.get(&h.addr, "/login?return_to=%2Fsearch%3Fq%3DCRLF_MARKER");
    assert_eq!(r.status, 303, "{}", r.body);
    let q = query_of(r.header("location").unwrap());
    let nonce = q
        .iter()
        .find(|(k, _)| k == "nonce")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    h.token_answer(answer(&nonce));
    let cb = jar.get(
        &h.addr,
        &format!(
            "/auth/callback?code=c-{}&state={}",
            h.now(),
            param(&q, "state")
        ),
    );
    (q, cb)
}

/// Sign out of the session in `jar` (the form's POST); the answer.
fn sign_out_jar(h: &H, jar: &mut Jar) -> Resp {
    let page = jar.get(&h.addr, "/search?q=CRLF_MARKER");
    assert_eq!(page.status, 200, "{}", page.body);
    let csrf = page
        .body
        .split("name=\"csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_string();
    let out = req(
        &h.addr,
        "POST",
        "/logout",
        &[
            ("Cookie", &jar.header()),
            ("Origin", PUBLIC),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        &format!("csrf={csrf}"),
    );
    assert_eq!(out.status, 303, "{}", out.body);
    jar.apply(&out);
    out
}

/// Every place a response could carry `needle`.
fn carries(r: &Resp, needle: &str) -> bool {
    r.body.contains(needle) || r.headers.iter().any(|(_, v)| v.contains(needle))
}

/// D39: with `openid`, a nonce goes out, the ID token is checked and kept
/// server-side; after sign-out the signed-out page posts it to the
/// provider's end-session endpoint as `id_token_hint` (never in a URL), for
/// that browser only, once. It is in no other response.
#[test]
fn sign_out_posts_the_id_token_hint_to_the_provider() {
    let h = harness_openid("");
    let mut seen: Vec<Resp> = Vec::new();
    let mut a = Jar::default();
    let mut id_a = String::new();
    let (q, cb) = sign_in_jar(&h, &mut a, |nonce| {
        id_a = h.signer.token(&id_claims(&h, "alice", nonce));
        json!({"access_token": h.token("alice"), "token_type": "Bearer", "id_token": id_a})
    });
    assert_eq!(cb.status, 303, "{}", cb.body);
    let nonce = param(&q, "nonce").to_string();
    assert_eq!(nonce.len(), 43);
    assert_ne!(nonce, param(&q, "state"));
    assert!(h.flow.counters.snapshot().contains(&("ok", 1)));
    seen.push(cb);
    let page = a.get(&h.addr, "/search?q=CRLF_MARKER");
    assert_alice(&page);
    seen.push(page);

    // The ID token is not a lanternfish credential: `aud` is the UI client.
    assert_eq!(tool_call(&h.addr, &id_a), 401);

    // A second browser, signed in as well, with its own ID token.
    let mut b = Jar::default();
    let mut id_b = String::new();
    let (_, cb) = sign_in_jar(&h, &mut b, |nonce| {
        id_b = h.signer.token(&id_claims(&h, "alice", nonce));
        json!({"access_token": h.token("alice"), "token_type": "Bearer", "id_token": id_b})
    });
    assert_eq!(cb.status, 303);
    assert_ne!(id_a, id_b);

    // Sign-out: the session ends, its ID token moves to a ticket whose
    // cookie is opaque.
    let out = sign_out_jar(&h, &mut a);
    let ticket = out
        .cookie("__Host-lf_logout")
        .expect("logout ticket cookie");
    assert_eq!(ticket.len(), 43);
    seen.push(out);

    // Another browser (b, still signed in elsewhere; and one with no
    // cookie at all; and one presenting a made-up ticket) never sees a's.
    let stranger = get(&h.addr, "/login?signed_out=1", None);
    let forged = get(
        &h.addr,
        "/login?signed_out=1",
        Some(("__Host-lf_logout", &"A".repeat(43))),
    );
    for r in [&stranger, &forged] {
        assert_eq!(r.status, 200);
        assert!(!r.body.contains("id_token_hint"), "{}", r.body);
    }
    seen.push(stranger);
    seen.push(forged);

    // a's signed-out page: one form, POST, to the end-session endpoint,
    // with the hint, the client id and the fixed return address.
    let gone = a.get(
        &h.addr,
        "/login?signed_out=1&post_logout_redirect_uri=https%3A%2F%2Fevil.test",
    );
    assert_eq!(gone.status, 200, "{}", gone.body);
    let form = format!(
        "<form class=\"idp-signout\" method=\"post\" action=\"{}/logout\">\
         <input type=\"hidden\" name=\"id_token_hint\" value=\"{id_a}\">\
         <input type=\"hidden\" name=\"client_id\" value=\"{CLIENT}\">\
         <input type=\"hidden\" name=\"post_logout_redirect_uri\" value=\"{PUBLIC}/login?signed_out=1\">\
         <button type=\"submit\">Sign out of your identity provider</button></form>",
        h.iss
    );
    assert!(gone.body.contains(&form), "{}", gone.body);
    assert!(!gone.body.contains("evil"));
    assert!(!gone.body.contains(&id_b), "b's token on a's page");
    assert_eq!(gone.body.matches(&id_a).count(), 1);
    assert!(!gone.body.contains("id_token_hint="), "never in a URL");
    assert!(!gone.headers.iter().any(|(_, v)| v.contains(&id_a)));
    assert_eq!(gone.header("cache-control"), Some("no-store"));
    // The form's target is allowed by the policy.
    assert!(
        gone.header("content-security-policy")
            .unwrap()
            .contains(&format!("form-action 'self' {};", h.srv.origin()))
    );
    // Single use: the cookie is cleared, and a reload shows the plain link.
    assert!(
        gone.set_cookies()
            .contains(&cleared("__Host-lf_logout").as_str())
    );
    let again = get(
        &h.addr,
        "/login?signed_out=1",
        Some(("__Host-lf_logout", &ticket)),
    );
    assert!(!again.body.contains("id_token_hint"), "{}", again.body);
    assert!(again.body.contains("/logout?client_id="), "{}", again.body);
    seen.push(again);

    // b's ticket shows b's token only.
    sign_out_jar(&h, &mut b);
    let gone_b = b.get(&h.addr, "/login?signed_out=1");
    assert!(gone_b.body.contains(&id_b) && !gone_b.body.contains(&id_a));

    // No other response carried either token.
    for r in &seen {
        assert!(!carries(r, &id_a) && !carries(r, &id_b), "{:?}", r.headers);
    }
}

/// D39: an ID token the bearer path would accept (Dex's cross-client
/// audience puts the lanternfish audience in ID tokens) is checked but
/// not kept: keeping it would put a lanternfish credential in a page. The
/// signed-out page falls back to the link without a hint.
#[test]
fn an_id_token_that_is_a_bearer_credential_is_not_kept() {
    let h = harness_openid("");
    let mut jar = Jar::default();
    let mut id = String::new();
    let (_, cb) = sign_in_jar(&h, &mut jar, |nonce| {
        let mut c = id_claims(&h, "alice", nonce);
        c["aud"] = json!(["lanternfish", CLIENT]);
        id = h.signer.token(&c);
        json!({"access_token": h.token("alice"), "token_type": "bearer", "id_token": id})
    });
    assert_eq!(cb.status, 303, "{}", cb.body);
    assert_eq!(
        tool_call(&h.addr, &id),
        200,
        "Dex-shaped: accepted as bearer"
    );
    assert_eq!(h.flow.counters.id_token_not_kept.load(Ordering::Relaxed), 1);
    sign_out_jar(&h, &mut jar);
    let gone = jar.get(&h.addr, "/login?signed_out=1");
    assert!(!gone.body.contains(&id), "{}", gone.body);
    assert!(gone.body.contains("/logout?client_id="), "{}", gone.body);

    // D39 review: the audience decides, not the time. With `nbf` an hour
    // ahead the bearer path refuses it today, but it becomes a credential
    // then: not kept either.
    let mut jar = Jar::default();
    let mut later = String::new();
    let (_, cb) = sign_in_jar(&h, &mut jar, |nonce| {
        let mut c = id_claims(&h, "alice", nonce);
        c["aud"] = json!([CLIENT, "lanternfish"]);
        c["nbf"] = json!(h.now() + 3600);
        later = h.signer.token(&c);
        json!({"access_token": h.token("alice"), "token_type": "Bearer", "id_token": later})
    });
    assert_eq!(cb.status, 303, "{}", cb.body);
    assert_eq!(tool_call(&h.addr, &later), 401, "not yet valid as a bearer");
    assert_eq!(h.flow.counters.id_token_not_kept.load(Ordering::Relaxed), 2);
    sign_out_jar(&h, &mut jar);
    let gone = jar.get(&h.addr, "/login?signed_out=1");
    assert!(!gone.body.contains("id_token_hint"), "{}", gone.body);
}

/// D39 review: an `end_session_endpoint` on another origin (with
/// `endpoints_cross_origin`) is in the policy's `form-action`, beside the
/// authorization origin, so the POST to it is allowed; the form posts there.
#[test]
fn a_cross_origin_end_session_endpoint_is_in_form_action() {
    let h = harness_full(
        Mode::CrossLogout,
        lanternfish_server::web::DEFAULT_MAX_CONCURRENT_EXCHANGES,
        "",
        OPENID,
    );
    let mut jar = Jar::default();
    let mut id = String::new();
    let (_, cb) = sign_in_jar(&h, &mut jar, |n| {
        id = h.signer.token(&id_claims(&h, "alice", n));
        json!({"access_token": h.token("alice"), "token_type": "Bearer", "id_token": id})
    });
    assert_eq!(cb.status, 303, "{}", cb.body);
    sign_out_jar(&h, &mut jar);
    let gone = jar.get(&h.addr, "/login?signed_out=1");
    assert!(
        gone.body
            .contains(&format!("method=\"post\" action=\"{CROSS_LOGOUT}\"")),
        "{}",
        gone.body
    );
    assert!(gone.body.contains(&id));
    let csp = gone.header("content-security-policy").unwrap();
    assert!(
        csp.contains(&format!(
            "form-action 'self' {} https://logout.example.test;",
            h.srv.origin()
        )),
        "{csp}"
    );
    // The sign-in page's policy lists both as well (one policy per UI).
    let start = jar.get(&h.addr, "/login");
    assert_eq!(start.status, 303);
}

/// D39: every ID-token defect refuses the sign-in with the one failure
/// page (no session), counted as `id_token`; the principal never comes
/// from the ID token.
#[test]
fn id_token_defects_refuse_the_sign_in() {
    let h = harness_openid("");
    let other = shape(&{
        let mut jar = Jar::default();
        let (_, r) = sign_in_jar(
            &h,
            &mut jar,
            |_| json!({"access_token": "opaque", "token_type": "Bearer"}),
        );
        r
    });
    assert_eq!(other.0, 400);
    let stranger = Signer::rsa(RSA_B, "k1");
    type Mk = Box<dyn Fn(&H, &str) -> Option<String>>;
    let edit = |k: &'static str, v: Value| -> Mk {
        Box::new(move |h: &H, n: &str| {
            let mut c = id_claims(h, "alice", n);
            if v.is_null() {
                c.as_object_mut().unwrap().remove(k);
            } else {
                c[k] = v.clone();
            }
            Some(h.signer.token(&c))
        })
    };
    let cases: Vec<(&str, Mk)> = vec![
        ("missing", Box::new(|_: &H, _: &str| None)),
        ("wrong nonce", edit("nonce", json!("A".repeat(43)))),
        ("no nonce", edit("nonce", Value::Null)),
        ("wrong aud", edit("aud", json!("someone-else"))),
        (
            "two aud, no azp",
            Box::new(|h: &H, n: &str| {
                let mut c = id_claims(h, "alice", n);
                c["aud"] = json!([CLIENT, "x"]);
                c.as_object_mut().unwrap().remove("azp");
                Some(h.signer.token(&c))
            }),
        ),
        ("wrong azp", edit("azp", json!("x"))),
        (
            "wrong iss",
            edit("iss", json!("https://idp.example.test/other")),
        ),
        ("expired", edit("exp", json!(T0 - 3600))),
        ("no iat", edit("iat", Value::Null)),
        ("no sub", edit("sub", Value::Null)),
        ("empty sub", edit("sub", json!(""))),
        ("numeric sub", edit("sub", json!(7))),
        ("other subject", edit("sub", json!("mallory"))),
        (
            "forged",
            Box::new(move |h: &H, n: &str| Some(stranger.token(&id_claims(h, "alice", n)))),
        ),
        ("oversize", edit("pad", json!("p".repeat(17 * 1024)))),
    ];
    for (what, mk) in &cases {
        let mut jar = Jar::default();
        let (_, r) = sign_in_jar(&h, &mut jar, |n| match mk(&h, n) {
            Some(id) => json!({"access_token": h.token("alice"), "token_type": "Bearer",
                               "id_token": id}),
            None => json!({"access_token": h.token("alice"), "token_type": "Bearer"}),
        });
        assert_eq!(shape(&r), other, "{what}");
        assert!(r.cookie(SESSION).is_none(), "{what}");
    }
    let mut jar = Jar::default();
    let (_, r) = sign_in_jar(
        &h,
        &mut jar,
        |_| json!({"access_token": h.token("alice"), "token_type": "Bearer", "id_token": 7}),
    );
    assert_eq!(shape(&r), other, "a non-string id_token");
    let c = h.flow.counters.snapshot();
    assert!(c.contains(&("id_token", cases.len() as u64)), "{c:?}");
    assert!(
        c.contains(&("exchange", 1)) && c.contains(&("ok", 0)),
        "{c:?}"
    );
}

/// D39: the subject comparison where it is defined. Okta: the access
/// token's `uid` against the ID token's `sub`. Entra-like pairwise `sub`
/// with `principal_claim = "oid"` and no `oid` in the ID token: nothing to
/// compare, the sign-in completes.
#[test]
fn id_token_subject_is_compared_only_where_defined() {
    let h = harness_openid("principal_claim = \"uid\"");
    let access = |h: &H| {
        h.signer.token(&claims_with(
            h,
            "alice.login@example.test",
            json!({"uid": "alice", "cid": CLIENT}),
        ))
    };
    for (id_sub, want) in [("alice", 303), ("mallory", 400)] {
        let mut jar = Jar::default();
        let (_, r) = sign_in_jar(&h, &mut jar, |n| {
            json!({"access_token": access(&h), "token_type": "Bearer",
                   "id_token": h.signer.token(&id_claims(&h, id_sub, n))})
        });
        assert_eq!(r.status, want, "Okta, ID sub {id_sub}: {}", r.body);
        if want == 303 {
            assert_alice(&jar.get(&h.addr, "/search?q=CRLF_MARKER"));
        }
    }
    let h = harness_openid("principal_claim = \"oid\"");
    let mut jar = Jar::default();
    let (_, r) = sign_in_jar(&h, &mut jar, |n| {
        let at = h
            .signer
            .token(&claims_with(&h, "pairwise-api", json!({"oid": "alice"})));
        json!({"access_token": at, "token_type": "Bearer",
               "id_token": h.signer.token(&id_claims(&h, "pairwise-ui", n))})
    });
    assert_eq!(r.status, 303, "{}", r.body);
    // With `oid` in the ID token, it must match.
    let mut jar = Jar::default();
    let (_, r) = sign_in_jar(&h, &mut jar, |n| {
        let at = h
            .signer
            .token(&claims_with(&h, "pairwise-api", json!({"oid": "alice"})));
        let mut c = id_claims(&h, "pairwise-ui", n);
        c["oid"] = json!("mallory");
        json!({"access_token": at, "token_type": "Bearer", "id_token": h.signer.token(&c)})
    });
    assert_eq!(r.status, 400);
}

/// D39 review (MEDIUM-1): the re-prompt check does not depend on the
/// browser's marker. A signs out; B, on the same computer with the site's
/// cookies cleared, signs in and the provider silently reuses A's session:
/// the server remembers A's sign-out, so an `auth_time` before it is
/// refused; the refusal marks B's browser, whose retry prompts. Another
/// principal is unaffected.
#[test]
fn a_sign_out_is_remembered_server_side() {
    let h = harness_openid("");
    let mut a = Jar::default();
    let (_, r) = sign_in_jar(&h, &mut a, fresh(&h, Some(h.now() - 60)));
    assert_eq!(r.status, 303);
    h.clock.advance(Duration::from_secs(30));
    sign_out_jar(&h, &mut a);
    let signed_out = h.now();
    h.clock.advance(Duration::from_secs(120));

    // B: no cookies at all, so no marker and no prompt=login.
    let mut b = Jar::default();
    let (q, r) = sign_in_jar(&h, &mut b, fresh(&h, Some(signed_out - 600)));
    assert!(!q.iter().any(|(k, _)| k == "prompt"));
    assert_eq!(r.status, 400, "A's provider session reused: {}", r.body);
    assert!(r.cookie(SESSION).is_none());
    assert!(r.set_cookies().contains(&MARKER_SET), "marks B");
    assert_eq!(b.names("__Host-lf_signed_out"), 1);
    assert_eq!(h.flow.counters.reprompt()[2], ("refused", 1));
    // B's retry prompts; a fresh provider sign-in completes and clears the
    // record.
    let (q, r) = sign_in_jar(&h, &mut b, fresh(&h, Some(h.now() - 5)));
    assert_eq!(param(&q, "prompt"), "login");
    assert_eq!(r.status, 303);
    assert_eq!(h.flow.counters.reprompt()[0], ("verified", 1));

    // Fresh without the marker: accepted at once.
    sign_out_jar(&h, &mut b);
    h.clock.advance(Duration::from_secs(60));
    let mut c = Jar::default();
    let (q, r) = sign_in_jar(&h, &mut c, fresh(&h, Some(h.now() - 10)));
    assert!(!q.iter().any(|(k, _)| k == "prompt"));
    assert_eq!(r.status, 303);
    assert_eq!(h.flow.counters.reprompt()[0], ("verified", 2));

    // Another principal, with an old provider sign-in: unaffected.
    sign_out_jar(&h, &mut c);
    let mut d = Jar::default();
    let (_, r) = sign_in_jar(&h, &mut d, |n| {
        let mut cl = id_claims(&h, "bob", n);
        cl["auth_time"] = json!(h.now() - 86_000);
        json!({"access_token": h.token("bob"), "token_type": "Bearer",
               "id_token": h.signer.token(&cl)})
    });
    assert_eq!(r.status, 303, "{}", r.body);
    assert_eq!(h.flow.counters.reprompt()[2], ("refused", 1));

    // An `auth_time` that is not a number is refused, like a stale one.
    sign_out_jar(&h, &mut d);
    let mut e = Jar::default();
    let (_, r) = sign_in_jar(&h, &mut e, |n| {
        let mut cl = id_claims(&h, "bob", n);
        cl["auth_time"] = json!(h.now().to_string());
        json!({"access_token": h.token("bob"), "token_type": "Bearer",
               "id_token": h.signer.token(&cl)})
    });
    assert_eq!(r.status, 400);
    assert_eq!(h.flow.counters.reprompt()[2], ("refused", 2));
}

/// D39 review (LOW-A): a provider that ignores `prompt=login` (or whose
/// clock is behind) refuses every retry, but the retries never renew the
/// marker: it keeps the expiry its sign-out gave it, so the loop lapses.
/// A forged callback (no pending sign-in of this browser) sets nothing.
#[test]
fn retries_never_renew_the_marker_and_forged_callbacks_set_nothing() {
    let h = harness_openid("");
    let mut jar = Jar::default();
    let (_, r) = sign_in_jar(&h, &mut jar, fresh(&h, Some(h.now() - 60)));
    assert_eq!(r.status, 303);
    let out = sign_out_jar(&h, &mut jar);
    assert!(out.set_cookies().contains(&MARKER_SET));
    let session_start = h.now() - 86_400;
    for _ in 0..3 {
        h.clock.advance(Duration::from_secs(3600));
        // The provider reuses its old session: auth_time a day old.
        let (q, r) = sign_in_jar(&h, &mut jar, fresh(&h, Some(session_start)));
        assert_eq!(param(&q, "prompt"), "login");
        assert_eq!(r.status, 400);
        assert!(
            !r.set_cookies()
                .iter()
                .any(|c| c.starts_with("__Host-lf_signed_out=")),
            "a retry renewed the marker: {:?}",
            r.set_cookies()
        );
        assert_eq!(jar.names("__Host-lf_signed_out"), 1);
    }
    assert_eq!(h.flow.counters.reprompt()[2], ("refused", 3));

    // Forged callbacks from a browser with no pending sign-in: only the
    // one clearing cookie, never the marker.
    for q in ["code=x&state=AAAA", "error=access_denied&state=x", "code=x"] {
        let r = get(&h.addr, &format!("/auth/callback?{q}"), None);
        assert_eq!(r.status, 400);
        assert_eq!(r.set_cookies().len(), 1, "{q}: {:?}", r.set_cookies());
        assert!(r.set_cookies()[0].ends_with("Max-Age=0"), "{q}");
    }
}

/// A token response whose ID token has `auth_time` = `at` (absent: none).
fn fresh(h: &H, at: Option<u64>) -> impl FnOnce(&str) -> Value + '_ {
    move |n: &str| {
        let mut c = id_claims(h, "alice", n);
        match at {
            Some(t) => c["auth_time"] = json!(t),
            None => {
                c.as_object_mut().unwrap().remove("auth_time");
            }
        }
        json!({"access_token": h.token("alice"), "token_type": "Bearer",
               "id_token": h.signer.token(&c)})
    }
}

/// D39 (closes D36's accepted limit where the provider sends `auth_time`):
/// after a sign-out, the next sign-in sends `prompt=login`, and its ID
/// token's `auth_time` must not be earlier than that sign-in's start (less
/// `leeway_s`). A stale one is refused (and the marker stays, so the retry
/// prompts again); a missing one is accepted and counted as unverified;
/// without `openid` nothing can be checked.
#[test]
fn reprompt_is_verified_by_auth_time() {
    let h = harness_openid("");
    let mut jar = Jar::default();
    let (q, r) = sign_in_jar(&h, &mut jar, fresh(&h, Some(h.now() - 3600)));
    assert_eq!(r.status, 303, "a first sign-in checks no auth_time");
    assert!(!q.iter().any(|(k, _)| k == "prompt"));
    let marker = "__Host-lf_signed_out";
    let rp = |h: &H| h.flow.counters.reprompt();
    for (at, want, counts) in [
        // An hour old: the provider did not prompt (refused); the retry
        // with a fresh one is verified.
        (Some(h.now() - 3600), 400, [1, 0, 1]),
        // Within the 60 s leeway of the sign-in's start.
        (Some(h.now() - 30), 303, [2, 0, 1]),
    ] {
        sign_out_jar(&h, &mut jar);
        let (q, r) = sign_in_jar(&h, &mut jar, fresh(&h, at));
        assert_eq!(param(&q, "prompt"), "login");
        assert_eq!(r.status, want, "{at:?}: {}", r.body);
        if want == 400 {
            assert_eq!(jar.names(marker), 1, "the retry prompts again");
            let (q, r) = sign_in_jar(&h, &mut jar, fresh(&h, Some(h.now())));
            assert_eq!(param(&q, "prompt"), "login");
            assert_eq!(r.status, 303);
        }
        let want: Vec<(&str, u64)> = vec![
            ("verified", counts[0]),
            ("unverified", counts[1]),
            ("refused", counts[2]),
        ];
        assert_eq!(rp(&h), want);
        assert_eq!(jar.names(marker), 0);
    }
    // No auth_time: accepted, counted as unverified; the server-side
    // record of the sign-out is not cleared by it.
    sign_out_jar(&h, &mut jar);
    let (_, r) = sign_in_jar(&h, &mut jar, fresh(&h, None));
    assert_eq!(r.status, 303);
    assert_eq!(rp(&h)[1], ("unverified", 1));
    h.clock.advance(Duration::from_secs(400));
    let (q, r) = sign_in_jar(&h, &mut jar, fresh(&h, Some(h.now() - 7200)));
    assert!(!q.iter().any(|(k, _)| k == "prompt"), "no marker");
    assert_eq!(r.status, 400, "the record still requires a fresh sign-in");
    let (q, r) = sign_in_jar(&h, &mut jar, fresh(&h, Some(h.now())));
    assert_eq!(param(&q, "prompt"), "login", "the refusal set the marker");
    assert_eq!(r.status, 303);
    // A verified sign-in cleared the record: with no sign-out since, an
    // old auth_time on a silent sign-in (an expired session) is fine.
    let (q, r) = sign_in_jar(&h, &mut jar, fresh(&h, Some(h.now() - 7200)));
    assert!(!q.iter().any(|(k, _)| k == "prompt"));
    assert_eq!(r.status, 303);

    // Without `openid`: no nonce, no ID token read, the re-prompt counted
    // as unverified.
    let h = harness(Mode::Discovery {
        methods: Some(vec!["S256"]),
        confirmed: false,
    });
    let mut jar = Jar::default();
    let (q, r) = sign_in_jar(
        &h,
        &mut jar,
        |_| json!({"access_token": h.token("alice"), "token_type": "Bearer", "id_token": "x.y.z"}),
    );
    assert_eq!(r.status, 303);
    assert!(!q.iter().any(|(k, _)| k == "nonce"));
    sign_out_jar(&h, &mut jar);
    let (q, r) = sign_in_jar(
        &h,
        &mut jar,
        |_| json!({"access_token": h.token("alice"), "token_type": "Bearer"}),
    );
    assert_eq!(param(&q, "prompt"), "login");
    assert_eq!(r.status, 303);
    assert_eq!(h.flow.counters.reprompt()[1], ("unverified", 1));
    // And the signed-out page with no end-session endpoint says so.
    let h = harness(Mode::Explicit {
        cross_authorize: false,
    });
    let s = h.sign_in(&h.token("alice"));
    let mut jar = Jar(vec![(SESSION.to_string(), s)]);
    sign_out_jar(&h, &mut jar);
    let gone = jar.get(&h.addr, "/login?signed_out=1");
    assert!(
        gone.body.contains("lanternfish cannot end it")
            && gone
                .body
                .contains("sign out at your identity provider itself"),
        "{}",
        gone.body
    );
}

/// 24, 25, 35: `check-config` with the UI (design §5.8).
#[test]
fn check_config_rules() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().display().to_string();
    let secret = dir.path().join("ui.secret");
    common::private_file(&secret, "s\n");
    let iss = "https://idp.example.test/realms/r";
    let ui = |extra_ui: &str, extra_oidc: &str| {
        format!(
            "[serve.ui]\nenabled = true\npublic_url = \"https://lf.example.test\"\n{extra_ui}\n\
             [serve.ui.oidc]\nclient_id = \"lf-ui\"\nscopes = [\"api://lf/search\"]\n{extra_oidc}\n"
        )
    };
    let check = |auth_extra: &str, rest: &str| {
        Config::parse(&oidc_util::config_toml(&data, iss, auth_extra, rest))
            .and_then(|c| c.validate().map(|()| c))
            .map_err(|e| format!("{e:#}"))
    };
    let ok = check("", &ui("", "")).unwrap();
    // 35: the `sub` warning, and none with `oid`.
    assert!(
        ok.warnings().iter().any(|w| w.contains("principal_claim")),
        "{:?}",
        ok.warnings()
    );
    let oid = check("principal_claim = \"oid\"", &ui("", "")).unwrap();
    // (Not counting the absent `auth.oidc.resource`, D54.)
    let other = |c: &Config| -> Vec<String> {
        c.warnings()
            .into_iter()
            .filter(|w| !w.contains("auth.oidc.resource"))
            .collect()
    };
    assert!(other(&oid).is_empty(), "{:?}", oid.warnings());
    // A disabled UI is not checked.
    assert!(check("", "[serve.ui]\nenabled = false\n").is_ok());
    let sec = format!("client_secret = \"file:{}\"", secret.display());
    assert!(check("", &ui("", &sec)).is_ok());
    let ep = "authorization_endpoint = \"https://idp.example.test/a\"\n\
              token_endpoint = \"https://idp.example.test/t\"";
    assert!(check("", &ui("", &format!("{ep}\npkce_s256_confirmed = true"))).is_ok());
    assert!(
        check(
            "jwks_uri = \"https://idp.example.test/certs\"",
            &ui("", &format!("{ep}\npkce_s256_confirmed = true"))
        )
        .is_ok()
    );
    assert!(check("azp_allowlist = [\"agent\", \"lf-ui\"]", &ui("", "")).is_ok());
    assert!(check("", &ui("", "max_concurrent_exchanges = 256")).is_ok());

    let cases: Vec<(String, String, &str)> = vec![
        (
            String::new(),
            "[serve.ui]\nenabled = true\n".into(),
            "public_url is required",
        ),
        (
            String::new(),
            ui("", "").replace("https://lf.example.test", "http://lf.example.test"),
            "loopback",
        ),
        (
            String::new(),
            ui("", "").replace("https://lf.example.test", "http://127.0.0.1:8080"),
            "must be https",
        ),
        (
            String::new(),
            ui("", "").replace("https://lf.example.test", "https://lf.example.test/ui"),
            "public_url",
        ),
        (
            String::new(),
            "[serve.ui]\nenabled = true\npublic_url = \"https://lf.example.test\"\n".into(),
            "serve.ui.oidc is required",
        ),
        (
            "azp_allowlist = [\"agent\"]".into(),
            ui("", ""),
            "azp_allowlist does not contain",
        ),
        (
            "jwks_uri = \"https://idp.example.test/certs\"".into(),
            ui("", ""),
            "discovery does not run",
        ),
        (
            String::new(),
            ui("", "").replace("[\"api://lf/search\"]", "[]"),
            "scopes must not be empty",
        ),
        (
            String::new(),
            ui("", "").replace("scopes = [\"api://lf/search\"]\n", ""),
            "scopes",
        ),
        (
            String::new(),
            ui("", "").replace("[\"api://lf/search\"]", "[\"a b\"]"),
            "not a single scope",
        ),
        (String::new(), ui("", ep), "pkce_s256_confirmed"),
        (
            String::new(),
            ui(
                "",
                "authorization_endpoint = \"https://idp.example.test/a\"\npkce_s256_confirmed = true",
            ),
            "both",
        ),
        (
            String::new(),
            ui(
                "",
                &format!(
                    "{}\npkce_s256_confirmed = true",
                    ep.replace("https://idp.example.test/t", "https://other.example.test/t")
                ),
            ),
            "another origin",
        ),
        (
            String::new(),
            ui(
                "",
                &format!(
                    "{}\npkce_s256_confirmed = true",
                    ep.replace("https://idp.example.test/t", "http://idp.example.test/t")
                ),
            ),
            "https://",
        ),
        (
            String::new(),
            ui("", "token_endpoint_auth = \"client_secret_post\""),
            "needs serve.ui.oidc.client_secret",
        ),
        (
            String::new(),
            ui("", &format!("{sec}\ntoken_endpoint_auth = \"none\"")),
            "\"none\"",
        ),
        (
            String::new(),
            ui("session_idle_s = 0", ""),
            "session_idle_s",
        ),
        (String::new(), ui("", "nonce = true"), "unknown field"),
        (
            String::new(),
            ui("", "max_concurrent_exchanges = 0"),
            "max_concurrent_exchanges",
        ),
        (
            String::new(),
            ui("", "max_concurrent_exchanges = 257"),
            "max_concurrent_exchanges",
        ),
        // 24: a user-editable principal claim is still refused with the UI.
        (
            "principal_claim = \"email\"".into(),
            ui("", ""),
            "principal_claim",
        ),
        (
            "principal_claim = \"preferred_username\"".into(),
            ui("", ""),
            "principal_claim",
        ),
    ];
    for (auth, rest, want) in &cases {
        let e = check(auth, rest).expect_err(rest);
        assert!(e.contains(want), "{auth} {rest}: {e}");
    }
    // D39: `login` is refused like `upn`; the override must name the claim
    // and never admits a refused one; setting it warns; an Okta issuer
    // with `sub`, and principal ids with `@`, warn.
    for (auth, want) in [
        ("principal_claim = \"login\"", "principal_claim"),
        (
            "principal_claim_is_stable = \"uid\"",
            "principal_claim_is_stable is \"uid\" but principal_claim is \"sub\"",
        ),
        (
            "principal_claim = \"email\"\nprincipal_claim_is_stable = \"email\"",
            "user-editable",
        ),
        ("principal_claim_is_stable = true", "invalid type"),
    ] {
        let e = check(auth, &ui("", "")).expect_err(auth);
        assert!(e.contains(want), "{auth}: {e}");
    }
    let st = check("principal_claim_is_stable = \"sub\"", "").unwrap();
    assert!(
        st.warnings()
            .iter()
            .any(|w| w.contains("principal_claim_is_stable is set")
                && w.contains("inherits everything")),
        "{:?}",
        st.warnings()
    );
    let okta = |extra: &str, rest: &str| {
        Config::parse(&oidc_util::config_toml(
            &data,
            "https://dev-1234.okta.com/oauth2/default",
            extra,
            rest,
        ))
        .unwrap()
    };
    let w = okta("", "").warnings();
    assert!(
        w.iter()
            .any(|w| w.contains("Okta domain") && w.contains("\"uid\"")),
        "{w:?}"
    );
    assert!(other(&okta("principal_claim = \"uid\"", "")).is_empty());
    // The override does not silence the Okta finding (D39 review).
    let w = okta("principal_claim_is_stable = \"sub\"", "").warnings();
    assert!(
        w.iter()
            .any(|w| w.contains("Okta domain") && w.contains("even with"))
            && w.iter()
                .any(|w| w.contains("principal_claim_is_stable is set")),
        "{w:?}"
    );
    let at = "[[principal]]\nid = \"oidc:alice@example.test\"\n";
    let w = check("principal_claim = \"oid\"", at).unwrap().warnings();
    assert!(
        w.iter()
            .any(|w| w.contains("look like logins") && w.contains("oidc:alice@example.test")),
        "{w:?}"
    );
    let w = check(
        "principal_claim = \"oid\"\nprincipal_claim_is_stable = \"oid\"",
        at,
    )
    .unwrap()
    .warnings();
    assert!(!w.iter().any(|w| w.contains("look like logins")), "{w:?}");
    // `[serve.ui.oidc]` in static mode.
    let tokens = dir.path().join("tokens.json");
    common::private_file(&tokens, "{\"tokens\": []}\n");
    let st = format!(
        "data_dir = \"{data}\"\n[serve]\nlisten = \"127.0.0.1:0\"\n[auth]\nmode = \"static\"\n\
         static_tokens = \"{}\"\n{}",
        tokens.display(),
        ui("", "")
    );
    let e = format!("{:#}", Config::parse(&st).unwrap().validate().unwrap_err());
    assert!(e.contains("auth.mode is static"), "{e}");
    let plain = st.replace(
        &ui("", ""),
        "[serve.ui]\nenabled = true\npublic_url = \"http://127.0.0.1:9000\"\n",
    );
    Config::parse(&plain).unwrap().validate().unwrap();
}

// -------------------------------------------------------- daemon binary

fn now_s() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// 26 and the `run.rs` wiring: the daemon serves the UI in OIDC mode
/// through discovery on a localhost TLS provider; a sign-in, a search and
/// a sign-out succeed, two refusals are counted, `/mcp` accepts the
/// public `Host`; afterwards the log holds no code, verifier, token
/// segment, cookie value or client secret.
#[test]
fn daemon_ui_sign_in_end_to_end() {
    let _g = common::serial();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let data = dir.path().join("data");
    let m = fixtures::build(&dir.path().join("fixtures")).unwrap();
    let idx = data.join("index");
    std::fs::create_dir_all(&idx).unwrap();
    {
        // `data_dir` must be 0700 (TM-G7).
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
    lanternfish_scm::store::Store::open(&lanternfish_scm::store::default_path(&data)).unwrap();

    let signer = Signer::rsa(RSA_A, "k1");
    let srv = TlsServer::start();
    let iss = format!("{}/realms/lf", srv.origin());
    srv.route(
        "/realms/lf/.well-known/openid-configuration",
        200,
        &[],
        json!({"issuer": iss, "jwks_uri": format!("{iss}/certs"),
               "authorization_endpoint": format!("{iss}/auth"),
               "token_endpoint": format!("{iss}/token"),
               "code_challenge_methods_supported": ["S256"]})
        .to_string()
        .into_bytes(),
    );
    srv.route("/realms/lf/certs", 200, &[], jwks(&[&signer]));
    let ca = dir.path().join("ca.pem");
    std::fs::write(&ca, oidc_util::CA_PEM).unwrap();
    let ops_token = dir.path().join("ops.token");
    common::private_file(&ops_token, "ops-4b2e-0123456789abcdef01234567\n");
    let secret = dir.path().join("ui.secret");
    common::private_file(&secret, &format!("{SECRET}\n"));
    let config = dir.path().join("lanternfish.toml");
    std::fs::write(
        &config,
        format!(
            r#"
data_dir = "{data}"
roles = ["serve"]

[serve]
listen = "127.0.0.1:0"

[serve.ui]
enabled = true
public_url = "{PUBLIC}"

[serve.ui.oidc]
client_id = "{CLIENT}"
client_secret = "file:{secret}"
token_endpoint_auth = "client_secret_post"
scopes = ["lanternfish-api"]

[ops]
listen = "127.0.0.1:0"
token = "file:{ops}"

[auth]
mode = "oidc"

[auth.oidc]
issuer = "{iss}"
audience = "lanternfish"
principal_claim = "oid"
principal_prefix = "oidc:"
ca_file = "{ca}"
"#,
            data = data.display(),
            secret = secret.display(),
            ops = ops_token.display(),
            ca = ca.display(),
        ),
    )
    .unwrap();
    let out = Command::new(common::bin())
        .args(["check-config", "--config"])
        .arg(&config)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let mut d = common::spawn(&config, &[]);
    let q = d.wait_query(Duration::from_secs(60));
    let ops = d.ops.lock().unwrap().clone();
    common::eventually(Duration::from_secs(20), "key set fetched", || {
        let (st, b) = common::request(
            &ops,
            "GET",
            "/readyz",
            Some("ops-4b2e-0123456789abcdef01234567"),
            b"",
        );
        let r: Value = serde_json::from_slice(&b).ok()?;
        (st == 200 && r["auth"]["oidc"]["state"] == "ok").then_some(())
    });

    let t = now_s();
    let access = signer.token(
        &json!({"iss": iss, "aud": "lanternfish", "sub": "pairwise-1", "oid": "alice-oid",
                                      "iat": t - 5, "exp": t + 600}),
    );
    srv.route(
        "/realms/lf/token",
        200,
        &[],
        json!({"access_token": access, "token_type": "Bearer", "id_token": "x.y.z"})
            .to_string()
            .into_bytes(),
    );
    let start = |path: &str| {
        let r = get(&q, path, None);
        assert_eq!(r.status, 303, "{}", r.body);
        let loc = r.header("location").unwrap().to_string();
        assert!(loc.starts_with(&format!("{iss}/auth?")), "{loc}");
        (
            r.login_cookie().unwrap(),
            param(&query_of(&loc), "state").to_string(),
        )
    };
    let send = |path: &str, c: &str| req(&q, "GET", path, &[("Cookie", c)], "");
    let mut cookies = Vec::new();
    // A refusal (wrong state) and a provider error.
    let (c1, _) = start("/login");
    let (_, s2) = start("/login");
    assert_eq!(
        send(&format!("/auth/callback?code=code-x1&state={s2}"), &c1).status,
        400
    );
    let (c3, s3) = start("/login");
    assert_eq!(
        send(
            &format!("/auth/callback?error=access_denied&state={s3}"),
            &c3
        )
        .status,
        400
    );
    // The sign-in.
    let (c, s) = start("/login?return_to=%2Fsearch%3Fq%3Dfunc");
    let cb = send(&format!("/auth/callback?code=code-9e2d71&state={s}"), &c);
    assert_eq!(cb.status, 303, "{}", cb.body);
    assert_eq!(cb.header("location"), Some("/search?q=func"));
    let session = cb.cookie(SESSION).unwrap();
    let page = get(&q, "/search?q=func", Some((SESSION, &session)));
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(page.body.contains("oidc:alice-oid"), "{}", page.body);
    let value = |c: &str| c.split_once('=').unwrap().1.to_string();
    cookies.extend([value(&c1), value(&c3), value(&c), session.clone()]);
    // The token request: client_secret_post.
    let (_, body) = srv
        .requests()
        .into_iter()
        .rfind(|(hd, _)| hd.starts_with("POST /realms/lf/token "))
        .unwrap();
    let form = decode_query(std::str::from_utf8(&body).unwrap()).unwrap();
    assert_eq!(param(&form, "client_secret"), SECRET);
    assert_eq!(param(&form, "client_id"), CLIENT);
    let verifier = param(&form, "code_verifier").to_string();
    // `/mcp` accepts the public authority (the proxy passes `Host`).
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}});
    let mcp = req(
        &q,
        "POST",
        "/mcp",
        &[
            ("Authorization", &format!("Bearer {access}")),
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
        ],
        &init.to_string(),
    );
    assert_eq!(mcp.status, 200, "{}", mcp.body);

    // D39: a flood of agent calls whose principal claim is a login: each is
    // refused, and the log gets one line for the cause, never the value.
    let login = "mallory.login@example.test";
    let reused = signer.token(
        &json!({"iss": iss, "aud": "lanternfish", "sub": "pairwise-2",
                                      "oid": login, "iat": t - 5, "exp": t + 600}),
    );
    for _ in 0..30 {
        assert_eq!(tool_call(&q, &reused), 401);
    }

    let (st, b) = common::request(
        &ops,
        "GET",
        "/metrics",
        Some("ops-4b2e-0123456789abcdef01234567"),
        b"",
    );
    assert_eq!(st, 200);
    let metrics = String::from_utf8(b).unwrap();
    for want in [
        "lf_ui_login_total{outcome=\"ok\"} 1",
        "lf_ui_login_total{outcome=\"no_pending\"} 1",
        "lf_ui_login_total{outcome=\"idp_error\"} 1",
        "lf_ui_login_exchange_bound_full_total 0",
        "lf_auth_failures_total{mode=\"oidc\",reason=\"reusable_login\"} 30",
        "lf_oidc_reusable_login_total{cause=\"contains_at\"} 30",
        "lf_oidc_reusable_login_total{cause=\"okta_sub\"} 0",
    ] {
        assert!(metrics.contains(want), "{want}\n{metrics}");
    }

    common::send_sigterm(&d.child);
    let deadline = Instant::now() + Duration::from_secs(30);
    while d.child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "no exit after SIGTERM");
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(100));
    let log = d.log.lock().unwrap().clone();
    assert!(log.contains("\"event\":\"ui_login_failed\""), "{log}");
    let lines: Vec<&str> = log
        .lines()
        .filter(|l| l.contains("\"event\":\"oidc_principal_looks_like_login\""))
        .collect();
    assert_eq!(lines.len(), 1, "one line per cause per interval: {log}");
    let ev: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(ev["level"], "warn");
    assert_eq!(ev["cause"], "contains_at");
    assert_eq!(ev["principal_claim"], "oid");
    assert_eq!(ev["id_claims_present"], json!(["sub"]));
    assert!(
        ev["fix"]
            .as_str()
            .unwrap()
            .contains("principal_claim_is_stable")
    );
    let refusals = log
        .lines()
        .filter(|l| l.contains("\"reason\":\"reusable_login\""))
        .count();
    assert!(
        (1..=5).contains(&refusals),
        "auth_refused is sampled: {refusals}"
    );
    assert!(
        !log.contains("mallory.login"),
        "the claim value reached the log"
    );
    let mut secrets: Vec<String> = vec![
        SECRET.into(),
        "code-9e2d71".into(),
        "code-x1".into(),
        verifier,
        s,
        s2,
        s3,
    ];
    secrets.extend(cookies);
    secrets.extend(access.split('.').map(str::to_string));
    for v in secrets {
        assert!(!log.contains(&v), "{v} reached the log");
    }
}

/// Every file under `dir`, recursively.
fn files_under(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            files_under(&p, out);
        } else {
            out.push(p);
        }
    }
}

/// SIGTERM, and wait for the exit.
fn stop(d: &mut common::Daemon) {
    common::send_sigterm(&d.child);
    let deadline = Instant::now() + Duration::from_secs(30);
    while d.child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "no exit after SIGTERM");
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(100));
}

/// D39 through the binary: with `openid`, the ID token is held in memory
/// only. A sign-out's ticket works before a restart and is gone after it;
/// no file under `data_dir` and no log line ever holds the token.
#[test]
fn daemon_keeps_the_id_token_in_memory_only() {
    let _g = common::serial();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let data = dir.path().join("data");
    let m = fixtures::build(&dir.path().join("fixtures")).unwrap();
    let idx = data.join("index");
    std::fs::create_dir_all(&idx).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
    lanternfish_scm::store::Store::open(&lanternfish_scm::store::default_path(&data)).unwrap();

    let signer = Signer::rsa(RSA_A, "k1");
    let srv = TlsServer::start();
    let iss = format!("{}/realms/lf", srv.origin());
    srv.route(
        "/realms/lf/.well-known/openid-configuration",
        200,
        &[],
        json!({"issuer": iss, "jwks_uri": format!("{iss}/certs"),
               "authorization_endpoint": format!("{iss}/auth"),
               "token_endpoint": format!("{iss}/token"),
               "end_session_endpoint": format!("{iss}/logout"),
               "code_challenge_methods_supported": ["S256"]})
        .to_string()
        .into_bytes(),
    );
    srv.route("/realms/lf/certs", 200, &[], jwks(&[&signer]));
    let ca = dir.path().join("ca.pem");
    std::fs::write(&ca, oidc_util::CA_PEM).unwrap();
    let ops_token = dir.path().join("ops.token");
    common::private_file(&ops_token, "ops-4b2e-0123456789abcdef01234567\n");
    let secret = dir.path().join("ui.secret");
    common::private_file(&secret, &format!("{SECRET}\n"));
    let config = dir.path().join("lanternfish.toml");
    std::fs::write(
        &config,
        format!(
            r#"
data_dir = "{data}"
roles = ["serve"]

[serve]
listen = "127.0.0.1:0"

[serve.ui]
enabled = true
public_url = "{PUBLIC}"

[serve.ui.oidc]
client_id = "{CLIENT}"
client_secret = "file:{secret}"
scopes = ["openid", "lanternfish-api"]

[ops]
listen = "127.0.0.1:0"
token = "file:{ops}"

[auth]
mode = "oidc"

[auth.oidc]
issuer = "{iss}"
audience = "lanternfish"
principal_claim = "oid"
principal_prefix = "oidc:"
ca_file = "{ca}"
"#,
            data = data.display(),
            secret = secret.display(),
            ops = ops_token.display(),
            ca = ca.display(),
        ),
    )
    .unwrap();
    let boot = || {
        let mut d = common::spawn(&config, &[]);
        let q = d.wait_query(Duration::from_secs(60));
        let ops = d.ops.lock().unwrap().clone();
        common::eventually(Duration::from_secs(20), "key set fetched", || {
            let (st, b) = common::request(
                &ops,
                "GET",
                "/readyz",
                Some("ops-4b2e-0123456789abcdef01234567"),
                b"",
            );
            let r: Value = serde_json::from_slice(&b).ok()?;
            (st == 200 && r["auth"]["oidc"]["state"] == "ok").then_some(())
        });
        (d, q)
    };
    let (mut d, q) = boot();

    // Two browsers sign in (each with its own nonce and ID token) and out.
    let mut id_tokens = Vec::new();
    let mut tickets = Vec::new();
    for who in ["a", "b"] {
        let mut jar = Jar::default();
        let r = jar.get(&q, "/login?return_to=%2Fsearch%3Fq%3Dfunc");
        assert_eq!(r.status, 303, "{}", r.body);
        let aq = query_of(r.header("location").unwrap());
        let t = now_s();
        let access = signer.token(&json!({"iss": iss, "aud": "lanternfish", "sub": "p",
                                          "oid": "alice-oid", "iat": t - 5, "exp": t + 600}));
        let id = signer.token(
            &json!({"iss": iss, "aud": CLIENT, "sub": format!("ui-{who}"),
                                      "oid": "alice-oid", "nonce": param(&aq, "nonce"),
                                      "iat": t - 5, "exp": t + 600, "auth_time": t - 5}),
        );
        srv.route(
            "/realms/lf/token",
            200,
            &[],
            json!({"access_token": access, "token_type": "Bearer", "id_token": id})
                .to_string()
                .into_bytes(),
        );
        let cb = jar.get(
            &q,
            &format!(
                "/auth/callback?code=code-{who}&state={}",
                param(&aq, "state")
            ),
        );
        assert_eq!(cb.status, 303, "{}", cb.body);
        let page = jar.get(&q, "/search?q=func");
        assert_eq!(page.status, 200, "{}", page.body);
        assert!(!carries(&cb, &id) && !carries(&page, &id));
        let csrf = page
            .body
            .split("name=\"csrf\" value=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap()
            .to_string();
        let out = req(
            &q,
            "POST",
            "/logout",
            &[
                ("Cookie", &jar.header()),
                ("Origin", PUBLIC),
                ("Content-Type", "application/x-www-form-urlencoded"),
            ],
            &format!("csrf={csrf}"),
        );
        assert_eq!(out.status, 303);
        assert!(!carries(&out, &id));
        tickets.push(out.cookie("__Host-lf_logout").unwrap());
        id_tokens.push(id);
    }
    // D39 review: alice-oid signed out, so a sign-in from a browser with no
    // marker whose ID token shows an hour-old provider sign-in is refused,
    // and the log gives the gap in seconds (an ignored prompt, not skew).
    {
        let mut jar = Jar::default();
        let r = jar.get(&q, "/login");
        let aq = query_of(r.header("location").unwrap());
        assert!(!aq.iter().any(|(k, _)| k == "prompt"));
        let t = now_s();
        let access = signer.token(&json!({"iss": iss, "aud": "lanternfish", "sub": "p",
                                          "oid": "alice-oid", "iat": t - 5, "exp": t + 600}));
        let id = signer.token(&json!({"iss": iss, "aud": CLIENT, "sub": "ui-c",
                                      "oid": "alice-oid", "nonce": param(&aq, "nonce"),
                                      "iat": t - 5, "exp": t + 600, "auth_time": t - 3600}));
        srv.route(
            "/realms/lf/token",
            200,
            &[],
            json!({"access_token": access, "token_type": "Bearer", "id_token": id})
                .to_string()
                .into_bytes(),
        );
        let cb = jar.get(
            &q,
            &format!("/auth/callback?code=code-c&state={}", param(&aq, "state")),
        );
        assert_eq!(cb.status, 400, "{}", cb.body);
        id_tokens.push(id);
    }
    // a's ticket works before the restart.
    let gone = get(
        &q,
        "/login?signed_out=1",
        Some(("__Host-lf_logout", &tickets[0])),
    );
    assert!(gone.body.contains(&id_tokens[0]), "{}", gone.body);
    // Nothing on disk holds either token.
    let mut files = Vec::new();
    files_under(dir.path(), &mut files);
    assert!(files.len() > 3, "{files:?}");
    for f in &files {
        let bytes = std::fs::read(f).unwrap_or_default();
        for id in &id_tokens {
            let sig = id.rsplit('.').next().unwrap().as_bytes();
            assert!(
                !bytes.windows(sig.len()).any(|w| w == sig),
                "{} holds an ID token",
                f.display()
            );
        }
    }

    // A restart drops every session and ticket: b's ticket is unknown.
    stop(&mut d);
    let mut log = d.log.lock().unwrap().clone();
    let (mut d2, q2) = boot();
    let after = get(
        &q2,
        "/login?signed_out=1",
        Some(("__Host-lf_logout", &tickets[1])),
    );
    assert_eq!(after.status, 200);
    assert!(!after.body.contains("id_token_hint"), "{}", after.body);
    assert!(after.body.contains("/logout?client_id="), "{}", after.body);
    // The residual (threat model R25): the restart also dropped alice-oid's
    // remembered sign-out, so the same hour-old provider sign-in now passes.
    {
        let mut jar = Jar::default();
        let r = jar.get(&q2, "/login");
        let aq = query_of(r.header("location").unwrap());
        let t = now_s();
        let access = signer.token(&json!({"iss": iss, "aud": "lanternfish", "sub": "p",
                                          "oid": "alice-oid", "iat": t - 5, "exp": t + 600}));
        let id = signer.token(&json!({"iss": iss, "aud": CLIENT, "sub": "ui-d",
                                      "oid": "alice-oid", "nonce": param(&aq, "nonce"),
                                      "iat": t - 5, "exp": t + 600, "auth_time": t - 3600}));
        srv.route(
            "/realms/lf/token",
            200,
            &[],
            json!({"access_token": access, "token_type": "Bearer", "id_token": id})
                .to_string()
                .into_bytes(),
        );
        let cb = jar.get(
            &q2,
            &format!("/auth/callback?code=code-d&state={}", param(&aq, "state")),
        );
        assert_eq!(cb.status, 303, "{}", cb.body);
        id_tokens.push(id);
    }
    stop(&mut d2);
    log.push_str(&d2.log.lock().unwrap());
    let refused = log
        .lines()
        .find(|l| l.contains("\"event\":\"ui_login_reprompt_refused\""))
        .expect("ui_login_reprompt_refused logged");
    let v: Value = serde_json::from_str(refused).unwrap();
    let behind = v["auth_time_behind_s"].as_i64().unwrap();
    assert!((3590..3700).contains(&behind), "{refused}");
    assert_eq!(v["leeway_s"], 60);
    for id in &id_tokens {
        for part in id.split('.').skip(1) {
            assert!(!log.contains(part), "an ID token segment reached the log");
        }
    }
}
