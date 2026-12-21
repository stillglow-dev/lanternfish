//! R124 (`docs/design/team-eval.md` §1.5, review L2): an authenticator
//! that cannot read its state answers [`AuthError::Unavailable`], which is
//! not a refusal. It is mapped at exactly three sites, each tested here:
//! the bearer middleware (both routers: the not-ready 503 body, byte for
//! byte), a UI page (the session is kept; a fixed 503 page) and the sign-in
//! form (the same page, not "wrong token"). Also `GET /v1/whoami`.

#[path = "support/web.rs"]
mod web;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use lanternfish_server::http::{HttpConfig, not_ready_router};
use lanternfish_server::principal::{AuthError, Authenticator, Principal, PrincipalId};
use lanternfish_server::toolset::Toolset;
use web::*;

/// alice's token works until `down` is set; then every bearer is
/// `Unavailable`.
#[derive(Debug)]
struct Flaky {
    inner: Arc<dyn Authenticator>,
    down: Arc<AtomicBool>,
}

impl Authenticator for Flaky {
    fn authenticate(&self, bearer: &str) -> Result<Principal, AuthError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(AuthError::Unavailable);
        }
        self.inner.authenticate(bearer)
    }

    fn principal_expiry(&self, p: &PrincipalId) -> Option<i64> {
        (p.as_str() == "alice").then_some(1_234_567)
    }
}

fn flaky() -> (Arc<dyn Authenticator>, Arc<AtomicBool>) {
    let down = Arc::new(AtomicBool::new(false));
    (
        Arc::new(Flaky {
            inner: tokens(),
            down: down.clone(),
        }),
        down,
    )
}

fn bearer(s: &Srv, method: &str, path: &str, tok: &str) -> Resp {
    let auth = format!("Bearer {tok}");
    raw(
        &s.addr,
        method,
        path,
        &[
            ("Host", &s.host),
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        if method == "POST" { b"{}" } else { b"" },
    )
}

fn serve_not_ready(auth: Arc<dyn Authenticator>) -> Srv {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let app = not_ready_router(Toolset::default(), auth, &HttpConfig::default());
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let l = tokio::net::TcpListener::from_std(l).unwrap();
            axum::serve(l, app).await.unwrap();
        });
    });
    Srv {
        host: addr.clone(),
        origin: format!("http://{addr}"),
        addr,
    }
}

#[test]
fn unavailable_maps_identically_at_every_site() {
    let (auth, down) = flaky();
    let s = serve(core(), auth.clone(), None, |_| {});
    let nr = serve_not_ready(auth);

    // The not-ready 503 of an authenticated caller: the reference bytes.
    let reference = bearer(&nr, "POST", "/v1/tools/search", ALICE);
    assert_eq!(reference.status, 503);

    let session = s.sign_in(ALICE);
    let login = s.get("/login", None, &[]);
    let login_cookie = login.cookie("lf_login").unwrap();
    let csrf = csrf_field(&login.text()).unwrap();

    down.store(true, Ordering::SeqCst);

    // 1. The bearer middleware, in both routers, on every route.
    for (srv, what) in [(&s, "serving"), (&nr, "not ready")] {
        for (m, p) in [
            ("POST", "/v1/tools/search"),
            ("POST", "/api/search"),
            ("GET", "/v1/identity"),
            ("GET", "/v1/whoami"),
        ] {
            let r = bearer(srv, m, p, ALICE);
            assert_eq!(r.status, 503, "{what} {p}");
            assert_eq!(r.body, reference.body, "{what} {p}");
            assert_eq!(r.header("www-authenticate"), None, "{what} {p}");
        }
    }
    // A malformed header is still the 401: shape is checked first.
    let r = raw(
        &s.addr,
        "GET",
        "/v1/whoami",
        &[("Host", &s.host), ("Authorization", "Basic x")],
        b"",
    );
    assert_eq!(r.status, 401);

    // 2. A UI page: the fixed 503 page, the session kept.
    let page = s.get("/search?q=HttpClient", Some(&session), &[]);
    assert_eq!(page.status, 503, "{}", page.text());
    assert!(page.text().contains("Temporarily unavailable"));
    let root = s.get("/", Some(&session), &[]);
    assert_eq!((root.status, root.body.clone()), (503, page.body.clone()));

    // 3. The sign-in form: the same page, not "wrong token".
    let r = s.post_form(
        "/login",
        Some(&login_cookie),
        &format!("csrf={}&token={}", enc(&csrf), enc(ALICE)),
    );
    assert_eq!((r.status, r.body.clone()), (503, page.body.clone()));

    // Back up: the session was never dropped, the pending sign-in works.
    down.store(false, Ordering::SeqCst);
    let page = s.get("/search?q=HttpClient", Some(&session), &[]);
    assert_eq!(page.status, 200);
    let r = s.post_form(
        "/login",
        Some(&login_cookie),
        &format!("csrf={}&token={}", enc(&csrf), enc(ALICE)),
    );
    assert_eq!(r.status, 303);
}

#[test]
fn whoami_reports_only_the_callers_own_id_kind_and_expiry() {
    let (auth, _) = flaky();
    let s = serve(core(), auth.clone(), None, |_| {});
    let nr = serve_not_ready(auth);
    for srv in [&s, &nr] {
        let r = bearer(srv, "GET", "/v1/whoami", ALICE);
        assert_eq!(r.status, 200);
        let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"principal": "alice", "kind": "user", "expires_at": 1_234_567, "token_expires_at": null})
        );
        let r = bearer(srv, "GET", "/v1/whoami", BOB);
        let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"principal": "bob", "kind": "user", "expires_at": null, "token_expires_at": null})
        );
        // Refused like every other route.
        let r = bearer(srv, "GET", "/v1/whoami", "nope");
        assert_eq!(r.status, 401);
    }
}
