//! Web UI sessions, CSRF, guards and headers (design `web-ui.md` §2.4,
//! §5, §6.2, §6.3; test plan items 6–13 and 28–31), in process on
//! `127.0.0.1:0` over the fixtures.

#[path = "support/answers.rs"]
mod answers;
#[path = "support/ticks.rs"]
mod ticks;
#[path = "support/web.rs"]
mod web;

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use answers::{Answers, assert_at_once};
use lanternfish_server::clock::ManualClock;
use lanternfish_server::principal::{AuthError, Authenticator, Principal};
use lanternfish_server::visibility::RefSetVisibility;
use lanternfish_server::web::login::{AuthRequest, CodeFlow, LoginOutcome, TokenRequest};
use lanternfish_server::web::{CSP, UiConfig};
use ticks::Ticks;
use web::*;

fn alice_srv() -> Srv {
    serve(core(), tokens(), None, |_| {})
}

#[test]
#[should_panic(expected = "4 of 10 bytes of the body")]
fn a_request_fails_when_the_answer_is_short() {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let _ = s.read(&mut [0; 4096]);
        s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nfour")
            .unwrap();
    });
    raw(&addr, "GET", "/", &[], b"");
}

const SECURITY: [(&str, &str); 6] = [
    ("content-security-policy", CSP),
    ("x-content-type-options", "nosniff"),
    ("x-frame-options", "DENY"),
    ("referrer-policy", "same-origin"),
    ("cross-origin-opener-policy", "same-origin"),
    ("cross-origin-resource-policy", "same-origin"),
];

fn assert_security(r: &Resp, ctx: &str, page: bool) {
    for (k, v) in SECURITY {
        assert_eq!(r.header(k), Some(v), "{ctx}: {k}");
    }
    if page {
        assert_eq!(r.header("cache-control"), Some("no-store"), "{ctx}");
        assert_eq!(r.header("vary"), Some("Cookie"), "{ctx}");
    } else {
        assert_eq!(
            r.header("cache-control"),
            Some("public, max-age=31536000, immutable"),
            "{ctx}"
        );
    }
}

#[test]
fn security_headers_on_every_ui_response() {
    let s = alice_srv();
    let c = s.sign_in(ALICE);
    let login = s.get("/login", None, &[]);
    let css = lanternfish_server::web::asset_paths().css;
    let cases: Vec<(&str, Resp, bool)> = vec![
        ("signed-out redirect", s.get("/search?q=x", None, &[]), true),
        ("root redirect", s.get("/", Some(&c), &[]), true),
        ("login page", login.clone(), true),
        (
            "signed-out page",
            s.get("/login?signed_out=1", None, &[]),
            true,
        ),
        (
            "search page",
            s.get("/search?q=HttpClient", Some(&c), &[]),
            true,
        ),
        ("empty search", s.get("/search", Some(&c), &[]), true),
        (
            "tool error page",
            s.get("/search?q=a%20OR%20b", Some(&c), &[]),
            true,
        ),
        (
            "bad query string",
            s.get("/search?q=%zz", Some(&c), &[]),
            true,
        ),
        (
            "host 400",
            // Allowed but not the public authority (a foreign name gets the
            // listener's 403 first, R128).
            raw(&s.addr, "GET", "/search", &[("Host", "localhost")], b""),
            true,
        ),
        (
            "fetch-metadata 403",
            s.get(
                "/search",
                Some(&c),
                &[
                    ("Sec-Fetch-Site", "cross-site"),
                    ("Sec-Fetch-Dest", "iframe"),
                ],
            ),
            true,
        ),
        ("csrf 403", s.post_form("/logout", Some(&c), "csrf=x"), true),
        ("405", s.get("/logout", Some(&c), &[]), true),
        (
            "file page",
            s.get("/file?repo=fixtures%2Falpha&path=README.md", Some(&c), &[]),
            true,
        ),
        (
            "file error page",
            s.get("/file?repo=fixtures%2Falpha&path=nope", Some(&c), &[]),
            true,
        ),
        (
            "file signed out",
            s.get("/file?repo=fixtures%2Falpha&path=README.md", None, &[]),
            true,
        ),
        (
            "asset 404",
            s.get("/assets/0000000000000000/app.css", None, &[]),
            true,
        ),
        ("asset", s.get(&css, None, &[]), false),
        // v2 browsing (design §15).
        ("repos page", s.get("/repos", Some(&c), &[]), true),
        (
            "tree page",
            s.get("/tree?repo=fixtures%2Falpha&path=src", Some(&c), &[]),
            true,
        ),
        (
            "tree error page",
            s.get("/tree?repo=fixtures%2Fnope", Some(&c), &[]),
            true,
        ),
        ("repos signed out", s.get("/repos?q=a", None, &[]), true),
        // v3 code navigation (design §16.3; nav off on this server).
        ("symbol page", s.get("/symbol?sym=x", Some(&c), &[]), true),
        ("symbol form", s.get("/symbol", Some(&c), &[]), true),
        ("symbol signed out", s.get("/symbol?sym=x", None, &[]), true),
        (
            "symbol fetch-metadata 403",
            s.get(
                "/symbol?sym=x",
                Some(&c),
                &[
                    ("Sec-Fetch-Site", "same-site"),
                    ("Sec-Fetch-Dest", "iframe"),
                ],
            ),
            true,
        ),
        (
            "tree fetch-metadata 403",
            s.get(
                "/tree?repo=fixtures%2Falpha",
                Some(&c),
                &[
                    ("Sec-Fetch-Site", "same-site"),
                    ("Sec-Fetch-Dest", "iframe"),
                ],
            ),
            true,
        ),
    ];
    for (ctx, r, page) in &cases {
        assert_security(r, ctx, *page);
    }
    let st: Vec<u16> = cases.iter().map(|(_, r, _)| r.status).collect();
    assert_eq!(
        st,
        [
            303, 303, 200, 200, 200, 200, 400, 400, 400, 403, 403, 405, 200, 404, 303, 404, 200,
            200, 200, 404, 303, 404, 404, 303, 403, 403
        ]
    );
    assert_eq!(
        cases[0].1.header("content-type"),
        None,
        "a redirect has no body"
    );
    assert_eq!(
        cases[2].1.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    assert!(cases[2].1.header("strict-transport-security").is_none());
    let https = serve(core(), tokens(), Some("https://ui.example.test"), |_| {});
    let r = https.get("/login", None, &[]);
    assert_security(&r, "https login", true);
    assert_eq!(
        r.header("strict-transport-security"),
        Some("max-age=31536000")
    );
}

#[test]
fn cookie_attributes_https_and_loopback() {
    let https = serve(core(), tokens(), Some("https://ui.example.test"), |_| {});
    let r = https.get("/login", None, &[]);
    let set = r.all("set-cookie");
    assert_eq!(set.len(), 1);
    assert!(
        set[0].starts_with("__Host-lf_login=")
            && set[0].ends_with("; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=600"),
        "{set:?}"
    );
    let login = r.cookie("__Host-lf_login").unwrap();
    let csrf = csrf_field(&r.text()).unwrap();
    let r = https.post_form(
        "/login",
        Some(&login),
        &format!("csrf={}&token={ALICE}", enc(&csrf)),
    );
    assert_eq!(r.status, 303);
    let set = r.all("set-cookie");
    assert!(
        set.iter().any(|c| c.starts_with("__Host-lf_session=")
            && c.ends_with("; Path=/; Secure; HttpOnly; SameSite=Lax")
            && !c.contains("Max-Age")
            && !c.contains("Domain")),
        "{set:?}"
    );
    assert!(
        set.contains(&"__Host-lf_login=; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=0"),
        "the pending cookie is cleared at sign-in: {set:?}"
    );

    let s = alice_srv();
    let port = s.addr.rsplit(':').next().unwrap();
    let r = s.get("/login", None, &[]);
    let set = r.all("set-cookie");
    assert!(
        set[0].starts_with(&format!("lf_login_{port}="))
            && set[0].ends_with("; Path=/; HttpOnly; SameSite=Lax; Max-Age=600")
            && !set[0].contains("Secure"),
        "{set:?}"
    );

    for bad in [
        "http://ui.example.test",
        "http://10.1.2.3:8080",
        "https://ui.example.test/app",
        "https://u:p@ui.example.test",
    ] {
        assert!(UiConfig::new(bad).is_err(), "{bad}");
    }
}

/// An authenticator whose answers the test changes (test 30).
#[derive(Debug, Default)]
struct Swap(Mutex<HashMap<String, Principal>>);

impl Swap {
    fn set(&self, tok: &str, p: Option<Principal>) {
        let mut m = self.0.lock().unwrap();
        match p {
            Some(p) => m.insert(tok.into(), p),
            None => m.remove(tok),
        };
    }
}

impl Authenticator for Swap {
    fn authenticate(&self, bearer: &str) -> Result<Principal, AuthError> {
        self.0
            .lock()
            .unwrap()
            .get(bearer)
            .cloned()
            .ok_or(AuthError::Unauthorized)
    }
}

fn signed_out_battery() -> Vec<String> {
    let mut v = vec!["/".to_string(), "/search".to_string()];
    for q in [
        // visible content, content only a hidden ref holds, nothing
        "q=HttpClient",
        "q=feature_x",
        "q=no-such-string-anywhere",
        "q=retries&refs=refs%2Fheads%2Ffeature-x",
        "q=x&refs=refs%2Fheads%2Fno-such-branch",
        "q=repo%3Aalpha-fork+main",
        "q=x&refs=refs%2Fheads%2Fmain&refs=refs%2Ftags%2F*&k=7&lpf=all",
        "garbage=%zz&q=1",
        "q=%zz",
        "zz=1",
    ] {
        v.push(format!("/search?{q}"));
    }
    // The file view: a visible file, a file only a hidden ref holds, a
    // hidden repo, nothing, a pinned link at a hidden tip, garbage.
    for q in [
        "repo=fixtures%2Falpha&path=README.md&lines=2-3",
        "repo=fixtures%2Falpha&ref=feature-x&path=src%2Ffeature_x.go",
        "repo=fixtures%2Falpha-fork&path=src%2Fhttp_client.go",
        "repo=fixtures%2Fnope&path=nope&from=9",
        "repo=fixtures%2Falpha&ref=main&path=README.md&at=0123456789abcdef0123456789abcdef01234567",
        "repo=%zz",
        "zz=1",
    ] {
        v.push(format!("/file?{q}"));
    }
    // v2 browsing (design §15): the repository list with filters and
    // cursors naming readable, hidden and absent repos; directories of a
    // readable repo, a hidden ref, a hidden repo, nothing, garbage.
    for q in [
        "",
        "q=alpha",
        "host=fixtures&after=fixtures%2Falpha-fork",
        "after=fixtures%2Fnope",
        "q=%zz",
    ] {
        v.push(format!("/repos?{q}"));
    }
    for q in [
        "repo=fixtures%2Falpha",
        "repo=fixtures%2Falpha&ref=feature-x&path=src",
        "repo=fixtures%2Falpha-fork&path=src",
        "repo=fixtures%2Fnope&ref=main&path=a%2F..%2Fb",
        "repo=%zz",
        "zz=1",
    ] {
        v.push(format!("/tree?{q}"));
    }
    v
}

#[test]
fn signed_out_answers_are_uniform() {
    // Three servers: alice's full view, bob's restricted view, and a view
    // that sees nothing; one explicit public URL, so cookie names and
    // origins cannot differ.
    let public = "http://127.0.0.1:9";
    let nothing = Arc::new(
        RefSetVisibility::from_json_str(r#"{"principals": {}}"#, std::time::SystemTime::UNIX_EPOCH)
            .unwrap(),
    );
    let fx = fixture();
    let clock = Arc::new(ManualClock::fixed());
    let swap = Arc::new(Swap::default());
    swap.set(ALICE, Some(Principal::user("alice")));
    swap.set("tok-gone", Some(Principal::user("alice")));
    let c2 = clock.clone();
    let servers = [
        serve(core(), swap.clone(), Some(public), move |cfg| {
            cfg.ui.as_mut().unwrap().clock = c2;
        }),
        serve(
            core_with(&fx.snap, visibility()),
            tokens(),
            Some(public),
            |_| {},
        ),
        serve(core_with(&fx.snap, nothing), tokens(), Some(public), |_| {}),
    ];
    // Cookie states on server 0: an expired session, and a session whose
    // token the authenticator no longer accepts.
    let expired = servers[0].sign_in(ALICE);
    clock.advance(Duration::from_secs(8 * 3600));
    let gone = servers[0].sign_in("tok-gone");
    swap.set("tok-gone", None);
    let cookies: [Option<String>; 4] = [
        None,
        Some("lf_session_9=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into()),
        Some(expired),
        Some(gone),
    ];
    for path in signed_out_battery() {
        let first = servers[0].get(&path, None, &[]);
        assert_eq!(first.status, 303, "{path}");
        let loc = first.header("location").unwrap().to_string();
        assert!(
            loc == "/login" || loc.starts_with("/login?return_to=%2F"),
            "{loc}"
        );
        assert!(first.header("set-cookie").is_none());
        assert!(first.body.is_empty());
        for (i, s) in servers.iter().enumerate() {
            for c in &cookies {
                let c = if i == 0 { c.as_deref() } else { None };
                let r = s.get(&path, c, &[]);
                assert_eq!(
                    (
                        r.status,
                        r.header("location"),
                        r.header("set-cookie"),
                        &r.body
                    ),
                    (303, Some(loc.as_str()), None, &first.body),
                    "{path} server {i} cookie {c:?}"
                );
            }
        }
    }
    // The rebuilt return URL keeps only the route's parameters, in order.
    let r = servers[1].get("/search?zz=1&lpf=all&q=a+b&k=", None, &[]);
    assert_eq!(
        r.header("location"),
        Some("/login?return_to=%2Fsearch%3Fq%3Da%2Bb%26lpf%3Dall")
    );
    let r = servers[1].get("/tree?path=src&zz=1&repo=fixtures%2Falpha&ref=", None, &[]);
    assert_eq!(
        r.header("location"),
        Some("/login?return_to=%2Ftree%3Frepo%3Dfixtures%252Falpha%26path%3Dsrc")
    );
    let r = servers[1].get("/repos?after=b&q=a", None, &[]);
    assert_eq!(
        r.header("location"),
        Some("/login?return_to=%2Frepos%3Fq%3Da%26after%3Db")
    );
}

#[test]
fn csrf_refusals_are_one_403() {
    let s = alice_srv();
    let a = s.sign_in(ALICE);
    let b = s.sign_in(BOB);
    let page = s.get("/search", Some(&a), &[]);
    let csrf_a = csrf_field(&page.text()).unwrap();
    let csrf_b = csrf_field(&s.get("/search", Some(&b), &[]).text()).unwrap();
    let ok_form = format!("csrf={}", enc(&csrf_a));
    let foreign = "http://evil.test";
    let post = |h: &[(&str, &str)], body: &str| {
        let mut hh: Vec<(&str, &str)> = vec![("Host", &s.host), ("Cookie", &a)];
        hh.extend_from_slice(h);
        raw(&s.addr, "POST", "/logout", &hh, body.as_bytes())
    };
    let form = ("Content-Type", "application/x-www-form-urlencoded");
    let origin = ("Origin", s.origin.as_str());
    let refused = [
        post(&[form], &ok_form),                      // no Origin
        post(&[form, ("Origin", foreign)], &ok_form), // foreign Origin
        post(&[form, origin, ("Sec-Fetch-Site", "cross-site")], &ok_form), // fetch metadata
        post(&[form, origin, ("Sec-Fetch-Site", "same-site")], &ok_form), // sibling host
        post(&[form, origin], ""),                    // no token
        post(&[form, origin], &format!("csrf={}", enc(&csrf_b))), // bob's token
        post(&[form, origin], "csrf=AAAA"),           // garbage
        post(&[("Content-Type", "text/plain"), origin], &ok_form), // not a form
        post(
            &[form, origin],
            &format!("{ok_form}&pad={}", "x".repeat(9000)),
        ), // over 8 KiB
        post(&[form, origin], &format!("{ok_form}&{ok_form}")), // two tokens
    ];
    for (i, r) in refused.iter().enumerate() {
        assert_eq!(r.status, 403, "case {i}");
        assert_eq!(r.body, refused[0].body, "case {i}: one fixed page");
        assert!(r.header("set-cookie").is_none(), "case {i}");
    }
    // The session survived every refusal.
    assert_eq!(s.get("/search", Some(&a), &[]).status, 200);
    // The unmasked token is refused too (it is not the masked form).
    assert_eq!(s.get("/logout", Some(&a), &[]).status, 405);
    // POST /login with a bad CSRF token is the same 403.
    let r = s.get("/login", None, &[]);
    let login = r.cookie("lf_login").unwrap();
    let bad = s.post_form(
        "/login",
        Some(&login),
        &format!("csrf={}&token={ALICE}", enc(&csrf_a)),
    );
    assert_eq!((bad.status, &bad.body), (403, &refused[0].body));
    let no_cookie = s.post_form(
        "/login",
        None,
        &format!(
            "csrf={}&token={ALICE}",
            enc(&csrf_field(&r.text()).unwrap())
        ),
    );
    assert_eq!(no_cookie.status, 403);
    // A real sign-out: 303, the cookie cleared, Clear-Site-Data, and the
    // session is gone.
    let out = post(&[form, origin, ("Sec-Fetch-Site", "same-origin")], &ok_form);
    assert_eq!(out.status, 303);
    assert_eq!(out.header("location"), Some("/login?signed_out=1"));
    assert_eq!(out.header("clear-site-data"), Some("\"cache\""));
    let name = a.split('=').next().unwrap();
    assert!(
        out.all("set-cookie")
            .iter()
            .any(|c| c.starts_with(&format!("{name}=;")) && c.contains("Max-Age=0"))
    );
    assert_eq!(s.get("/search", Some(&a), &[]).status, 303);
    assert_eq!(
        s.get("/search", Some(&b), &[]).status,
        200,
        "bob is untouched"
    );
    let notice = s.get("/login?signed_out=1", None, &[]);
    assert!(notice.text().contains("You are signed out of lanternfish."));
    assert!(
        notice.header("set-cookie").is_none(),
        "no new sign-in started"
    );
}

#[test]
fn session_lifetime_with_injected_clock() {
    let clock = Arc::new(ManualClock::fixed());
    let c2 = clock.clone();
    let s = serve(core(), tokens(), None, move |cfg| {
        cfg.ui.as_mut().unwrap().clock = c2;
    });
    let a = s.sign_in(ALICE);
    let a2 = s.sign_in(ALICE);
    assert_ne!(a, a2, "a new id at every sign-in");
    clock.advance(Duration::from_secs(8 * 3600 - 60));
    assert_eq!(s.get("/search", Some(&a), &[]).status, 200);
    clock.advance(Duration::from_secs(120));
    assert_eq!(
        s.get("/search", Some(&a), &[]).status,
        200,
        "idle is per use"
    );
    assert_eq!(s.get("/search", Some(&a2), &[]).status, 303, "8 h idle");
    // The login cookie is not a session.
    let login = s.get("/login", None, &[]).cookie("lf_login").unwrap();
    assert_eq!(s.get("/search", Some(&login), &[]).status, 303);
}

#[test]
fn one_credential_per_surface() {
    let s = alice_srv();
    let c = s.sign_in(ALICE);
    // A session cookie on the API is the uniform 401.
    let r = raw(
        &s.addr,
        "POST",
        "/v1/tools/read_file",
        &[
            ("Host", &s.host),
            ("Cookie", &c),
            ("Content-Type", "application/json"),
        ],
        br#"{"repo":"fixtures/alpha","path":"README.md"}"#,
    );
    assert_eq!(r.status, 401);
    assert_eq!(r.text(), r#"{"error":{"code":"unauthorized"}}"#);
    // A bearer header on a page is the signed-out redirect.
    let r = s.get(
        "/search?q=x",
        None,
        &[("Authorization", &format!("Bearer {ALICE}"))],
    );
    assert_eq!(r.status, 303);
    assert_eq!(
        r.header("location"),
        Some("/login?return_to=%2Fsearch%3Fq%3Dx")
    );
}

#[test]
fn host_must_be_the_public_authority() {
    let s = alice_srv();
    let c = s.sign_in(ALICE);
    let port = s.addr.rsplit(':').next().unwrap();
    let local = format!("[::1]:{port}");
    // Names the listener allows (R128) that are not the public authority:
    // the UI's own 400. (`localhost` on the public port is redirected,
    // R159, `localhost_redirects_to_the_public_url`.)
    let mut bodies = Vec::new();
    for host in [local.as_str(), "127.0.0.1", "localhost"] {
        for path in ["/search", "/login", "/"] {
            let r = raw(&s.addr, "GET", path, &[("Host", host), ("Cookie", &c)], b"");
            assert_eq!(r.status, 400, "{host} {path}");
            // `[::1]` on the right port gets the address to use instead
            // (the next test); every other refusal is one page.
            if host != local {
                bodies.push(r.body);
            }
        }
    }
    assert!(bodies.windows(2).all(|w| w[0] == w[1]), "one fixed page");
    // Foreign names, an empty Host and two Host headers: the listener's one
    // 403 (R128), before the UI's guard.
    let mut refusals = Vec::new();
    for host in ["evil.test", ""] {
        for path in ["/search", "/login", "/"] {
            let r = raw(&s.addr, "GET", path, &[("Host", host), ("Cookie", &c)], b"");
            assert_eq!(r.status, 403, "{host} {path}");
            refusals.push(r.body);
        }
    }
    let r = raw(
        &s.addr,
        "POST",
        "/logout",
        &[("Host", "evil.test"), ("Origin", &s.origin)],
        b"",
    );
    assert_eq!(r.status, 403);
    refusals.push(r.body);
    let r = raw(
        &s.addr,
        "GET",
        "/login",
        &[("Host", &s.host), ("Host", &s.host)],
        b"",
    );
    assert_eq!(r.status, 403);
    refusals.push(r.body);
    assert!(
        refusals
            .iter()
            .all(|b| b == br#"{"error":{"code":"forbidden_host"}}"#)
    );
}

/// R125: a loopback name on the right port that is not the public
/// authority (`localhost:PORT` against `http://127.0.0.1:PORT`) is still
/// refused with a 400, and now the page names the address to use (R159: a
/// page `GET`/`HEAD` on `localhost` is redirected instead; `[::1]` and
/// every other method keep this 400). Nothing
/// else changes: no session, no cookie, no Origin change, and every other
/// wrong Host (another name, another port, a non-loopback public URL)
/// gets the one fixed page, which names no address.
#[test]
fn localhost_is_refused_naming_the_address_to_use() {
    let s = alice_srv();
    let c = s.sign_in(ALICE);
    let port = s.addr.rsplit(':').next().unwrap();
    {
        let host = format!("[::1]:{port}");
        for path in ["/login", "/search", "/"] {
            let r = raw(
                &s.addr,
                "GET",
                path,
                &[("Host", &host), ("Cookie", &c)],
                b"",
            );
            assert_eq!(r.status, 400, "{host} {path}");
            let t = r.text();
            assert!(
                t.contains(&format!("Open {} instead", s.origin)),
                "{host} {path}: {t}"
            );
            assert!(r.header("set-cookie").is_none(), "{host} {path}");
            assert_security(&r, &format!("{host} {path}"), true);
        }
    }
    // The sign-in form is not served on that Host, and a login POST from it
    // is refused before any token is looked at.
    let r = raw(
        &s.addr,
        "POST",
        "/login",
        &[
            ("Host", &format!("localhost:{port}")),
            ("Origin", &format!("http://localhost:{port}")),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        format!("token={ALICE}&csrf=x").as_bytes(),
    );
    assert_eq!(r.status, 400);
    assert!(
        r.text().contains(&format!("Open {} instead", s.origin)),
        "POST localhost:{port}: {}",
        r.text()
    );
    assert!(r.header("set-cookie").is_none());
    // Not the hint: another port, no port (allowed names, the UI's fixed
    // page); another name or none (the listener's 403, R128).
    let fixed = raw(&s.addr, "GET", "/login", &[("Host", "127.0.0.1")], b"").body;
    for host in ["localhost:1", "localhost"] {
        let r = raw(&s.addr, "GET", "/login", &[("Host", host)], b"");
        assert_eq!((r.status, &r.body), (400, &fixed), "{host:?}");
    }
    for host in ["127.0.0.2:1", "evil.test:80", ""] {
        let r = raw(&s.addr, "GET", "/login", &[("Host", host)], b"");
        assert_eq!(r.status, 403, "{host:?}");
    }
    // A public URL that is not loopback: localhost on its port is a plain
    // wrong Host, and the page does not name the public address.
    let p = serve(
        core(),
        tokens(),
        Some("https://code.example.test:8443"),
        |_| {},
    );
    let port = p.addr.rsplit(':').next().unwrap();
    let r = raw(
        &p.addr,
        "GET",
        "/login",
        &[("Host", &format!("localhost:{port}"))],
        b"",
    );
    assert_eq!((r.status, &r.body), (400, &fixed));
    let r = raw(&p.addr, "GET", "/login", &[("Host", "localhost:8443")], b"");
    assert_eq!((r.status, &r.body), (400, &fixed));
}

/// R159: with a loopback public URL, a `GET` or `HEAD` of a UI page whose
/// `Host` is `localhost` (any case) on the public URL's port answers `302`
/// to the same path and query on the public URL: a fixed body, no cookie
/// set, none read (a session cookie changes nothing). The `Location` is
/// built from `public_url` and the request's origin-form target only.
#[test]
fn localhost_redirects_to_the_public_url() {
    let s = alice_srv();
    let c = s.sign_in(ALICE);
    let port = s.addr.rsplit(':').next().unwrap();
    let mut bodies = Vec::new();
    for host in [
        format!("localhost:{port}"),
        format!("LOCALHOST:{port}"),
        format!("LocalHost:{port}"),
    ] {
        for target in [
            "/",
            "/login",
            "/search?q=a%20b&x=%zz&y=%E2%9C%93",
            "/file?repo=r&path=a/b.rs&lines=3-4",
        ] {
            for method in ["GET", "HEAD"] {
                for cookie in [None, Some(c.as_str())] {
                    let mut h = vec![("Host", host.as_str())];
                    if let Some(c) = cookie {
                        h.push(("Cookie", c));
                    }
                    let ctx = format!("{method} {host} {target} cookie={}", cookie.is_some());
                    let r = raw(&s.addr, method, target, &h, b"");
                    assert_eq!(r.status, 302, "{ctx}");
                    assert_eq!(
                        r.header("location"),
                        Some(format!("{}{target}", s.origin).as_str()),
                        "{ctx}"
                    );
                    assert!(r.header("set-cookie").is_none(), "{ctx}");
                    assert_security(&r, &ctx, true);
                    if method == "GET" {
                        bodies.push(r.body);
                    } else {
                        assert!(r.body.is_empty(), "{ctx}");
                    }
                }
            }
        }
    }
    assert!(!bodies.is_empty());
    assert!(
        bodies.windows(2).all(|w| w[0] == w[1]),
        "one fixed body, nothing from the request"
    );
    let body = String::from_utf8(bodies[0].clone()).unwrap();
    assert!(
        !body.contains("search") && !body.contains(&s.origin),
        "{body}"
    );

    let local = format!("localhost:{port}");
    let fixed = raw(&s.addr, "GET", "/login", &[("Host", "127.0.0.1")], b"").body;
    // Other methods keep R125's 400, before any token or CSRF check.
    for method in ["POST", "PUT", "DELETE", "OPTIONS"] {
        let r = raw(
            &s.addr,
            method,
            "/login",
            &[
                ("Host", &local),
                ("Origin", &format!("http://{local}")),
                ("Content-Type", "application/x-www-form-urlencoded"),
                ("Cookie", &c),
            ],
            format!("token={ALICE}&csrf=x").as_bytes(),
        );
        assert_ne!(r.status, 302, "{method}");
        assert!(r.header("location").is_none(), "{method}");
        assert!(r.header("set-cookie").is_none(), "{method}");
    }
    let r = raw(
        &s.addr,
        "POST",
        "/logout",
        &[("Host", &local), ("Origin", &format!("http://{local}"))],
        b"csrf=x",
    );
    assert_eq!(r.status, 400);
    // An absolute-form target, even one naming `localhost` on the port:
    // no redirect, the R125 page.
    let r = raw(
        &s.addr,
        "GET",
        &format!("http://{local}/search?q=x"),
        &[("Host", &local)],
        b"",
    );
    assert_eq!(r.status, 400);
    assert!(r.header("location").is_none());
    // A `//`-prefixed target can never send the browser off-site.
    for target in ["//evil.test", "//evil.test/search", "//evil.test/?q=x"] {
        let r = raw(&s.addr, "GET", target, &[("Host", &local)], b"");
        assert_ne!(r.status, 302, "{target}");
        assert!(r.header("location").is_none(), "{target}");
    }
    // Not `localhost` on the public port: unchanged. Another port or none
    // (the UI's fixed 400), `[::1]` (R125's hint), and names outside the
    // allowlist, rebound or not (the listener's 403, R128).
    for host in ["localhost:1", "localhost", "127.0.0.1"] {
        let r = raw(&s.addr, "GET", "/login", &[("Host", host)], b"");
        assert_eq!((r.status, &r.body), (400, &fixed), "{host:?}");
    }
    let r = raw(
        &s.addr,
        "GET",
        "/login",
        &[("Host", &format!("[::1]:{port}"))],
        b"",
    );
    assert_eq!(r.status, 400);
    assert!(r.header("location").is_none());
    for host in [
        format!("evil.test:{port}"),
        format!("localhost.evil.test:{port}"),
        format!("localhost.:{port}"),
        "evil.test".to_string(),
    ] {
        let r = raw(&s.addr, "GET", "/login", &[("Host", &host)], b"");
        assert_eq!(r.status, 403, "{host:?}");
        assert_eq!(
            r.body, br#"{"error":{"code":"forbidden_host"}}"#,
            "{host:?}"
        );
    }
    // A public URL that is not loopback: `localhost` keeps the fixed 400.
    let p = serve(
        core(),
        tokens(),
        Some("https://code.example.test:8443"),
        |_| {},
    );
    let pport = p.addr.rsplit(':').next().unwrap();
    for host in [format!("localhost:{pport}"), "localhost:8443".to_string()] {
        let r = raw(&p.addr, "GET", "/login", &[("Host", &host)], b"");
        assert_eq!((r.status, &r.body), (400, &fixed), "{host}");
        assert!(r.header("location").is_none(), "{host}");
    }
}

/// R159: with `public_url` on its scheme's default port, a browser sends
/// `Host: localhost` without a port, and that is the same port.
#[test]
fn portless_localhost_redirects_when_public_url_uses_the_default_port() {
    use lanternfish_server::web::url::PublicUrl;
    let u = PublicUrl::parse("http://127.0.0.1").unwrap();
    assert!(u.localhost_redirects("localhost"));
    assert!(u.localhost_redirects("LOCALHOST:80"));
    assert!(!u.localhost_redirects("localhost:8080"));
    assert!(!u.localhost_redirects("127.0.0.1"));
    assert!(!u.localhost_redirects("[::1]"));
    let u = PublicUrl::parse("http://127.0.0.1:8765").unwrap();
    assert!(u.localhost_redirects("localhost:8765"));
    assert!(u.localhost_redirects("Localhost:8765"));
    assert!(!u.localhost_redirects("localhost"));
    assert!(!u.localhost_redirects("localhost:08765x"));
    assert!(!u.localhost_redirects("localhost.:8765"));
    // Its own origin never redirects (no loop): a `localhost` public URL
    // compares by name (any case) and port (written out or default).
    let u = PublicUrl::parse("http://localhost:80").unwrap();
    assert!(!u.localhost_redirects("localhost"));
    assert!(!u.localhost_redirects("localhost:80"));
    let u = PublicUrl::parse("https://localhost:443").unwrap();
    assert!(!u.localhost_redirects("localhost"));
    assert!(!u.localhost_redirects("Localhost:443"));
    let u = PublicUrl::parse("http://localhost:8765").unwrap();
    assert!(!u.localhost_redirects("localhost:8765"));
    assert!(!u.localhost_redirects("LOCALHOST:8765"));
    let u = PublicUrl::parse("https://[::1]:8443").unwrap();
    assert!(u.localhost_redirects("localhost:8443"));
    let u = PublicUrl::parse("https://code.example.test:8443").unwrap();
    assert!(!u.localhost_redirects("localhost:8443"));
}

#[test]
fn unknown_paths_keep_the_api_answers() {
    let ui = alice_srv();
    let api = serve(core(), tokens(), None, |cfg| cfg.ui = None);
    let bearer = format!("Bearer {ALICE}");
    for path in [
        "/nope",
        "/search/",
        "/favicon.ico",
        "/login/x",
        "/assets/x",
        "/tree/",
        "/repos/",
        "/tree/x",
    ] {
        for (h, want) in [
            (vec![], 401),
            (vec![("Origin", "http://evil.test")], 403),
            (vec![("Authorization", bearer.as_str())], 404),
        ] {
            let a = ui.get(path, None, &h);
            let b = api.get(path, None, &h);
            assert_eq!(a.status, want, "{path} {h:?}");
            assert_eq!((a.status, &a.body), (b.status, &b.body), "{path} {h:?}");
            assert!(
                a.header("content-security-policy").is_none(),
                "{path}: an API answer"
            );
        }
    }
    // Every page carries the icon, so browsers do not ask for /favicon.ico.
    let c = ui.sign_in(ALICE);
    for (path, cookie) in [
        ("/login", None),
        ("/login?signed_out=1", None),
        ("/search", Some(c.as_str())),
        ("/search?q=HttpClient", Some(c.as_str())),
        ("/search?q=a%20OR%20b", Some(c.as_str())),
        ("/repos", Some(c.as_str())),
        ("/tree?repo=fixtures%2Falpha", Some(c.as_str())),
    ] {
        let t = ui.get(path, cookie, &[]).text();
        assert!(
            t.contains("<link rel=\"icon\" type=\"image/svg+xml\" href=\"/assets/"),
            "{path}"
        );
    }
}

#[test]
fn fetch_metadata_policy() {
    let s = alice_srv();
    let c = s.sign_in(ALICE);
    let refused = s.get("/search?q=x", None, &[]);
    assert_eq!(refused.status, 303);
    let fixed_403 = s.get(
        "/search?q=x",
        Some(&c),
        &[
            ("Sec-Fetch-Site", "cross-site"),
            ("Sec-Fetch-Mode", "navigate"),
            ("Sec-Fetch-Dest", "iframe"),
        ],
    );
    assert_eq!(fixed_403.status, 403);
    for (site, mode, dest) in [
        ("cross-site", "no-cors", "image"),
        ("cross-site", "cors", "empty"),
        ("same-site", "navigate", "iframe"),
        ("same-site", "no-cors", "script"),
        ("cross-site", "navigate", "embed"),
    ] {
        for cookie in [Some(c.as_str()), None] {
            // Refused before any session lookup: the same page signed in
            // or not.
            let r = s.get(
                "/search?q=x",
                cookie,
                &[
                    ("Sec-Fetch-Site", site),
                    ("Sec-Fetch-Mode", mode),
                    ("Sec-Fetch-Dest", dest),
                ],
            );
            assert_eq!(
                (r.status, &r.body),
                (403, &fixed_403.body),
                "{site} {mode} {dest}"
            );
        }
        let r = s.get(
            "/login",
            None,
            &[
                ("Sec-Fetch-Site", site),
                ("Sec-Fetch-Mode", mode),
                ("Sec-Fetch-Dest", dest),
            ],
        );
        assert_eq!(r.status, 403, "/login {site} {mode} {dest}");
    }
    // A cross-site top-level navigation (a shared link) is served, as are
    // same-origin, user-typed and header-less requests.
    for h in [
        vec![
            ("Sec-Fetch-Site", "cross-site"),
            ("Sec-Fetch-Mode", "navigate"),
            ("Sec-Fetch-Dest", "document"),
        ],
        vec![
            ("Sec-Fetch-Site", "same-origin"),
            ("Sec-Fetch-Mode", "cors"),
            ("Sec-Fetch-Dest", "empty"),
        ],
        vec![
            ("Sec-Fetch-Site", "none"),
            ("Sec-Fetch-Mode", "navigate"),
            ("Sec-Fetch-Dest", "document"),
        ],
        vec![],
    ] {
        assert_eq!(
            s.get("/search?q=HttpClient", Some(&c), &h).status,
            200,
            "{h:?}"
        );
    }
    // Assets are subresources: not subject to it (CORP covers them).
    let css = lanternfish_server::web::asset_paths().css;
    assert_eq!(
        s.get(
            &css,
            None,
            &[
                ("Sec-Fetch-Site", "cross-site"),
                ("Sec-Fetch-Mode", "no-cors"),
                ("Sec-Fetch-Dest", "style")
            ]
        )
        .status,
        200
    );
}

#[test]
fn session_ends_when_the_principal_changes() {
    let swap = Arc::new(Swap::default());
    swap.set("tok-a", Some(Principal::user("alice")));
    let s = serve(core(), swap.clone(), None, |_| {});
    let c = s.sign_in("tok-a");
    let page = s.get("/search", Some(&c), &[]);
    assert_eq!(page.status, 200);
    assert!(
        page.text()
            .contains("<span class=\"principal\" title=\"alice\">alice</span>")
    );
    // The same token now authenticates as someone else: the session ends
    // and stays ended even when the old answer comes back.
    swap.set("tok-a", Some(Principal::user("mallory")));
    assert_eq!(s.get("/search", Some(&c), &[]).status, 303);
    swap.set("tok-a", Some(Principal::user("alice")));
    assert_eq!(s.get("/search", Some(&c), &[]).status, 303);
    // A display-name change is a different principal too.
    let c = s.sign_in("tok-a");
    swap.set(
        "tok-a",
        Some(Principal {
            display: "Alice Renamed".into(),
            ..Principal::user("alice")
        }),
    );
    assert_eq!(s.get("/search", Some(&c), &[]).status, 303);

    // Typed tokens get the bearer path's shape rules: a space is refused
    // exactly like an unknown token.
    swap.set("a b", Some(Principal::user("spacey")));
    let attempt = |tok: &str| {
        let r = s.get("/login", None, &[]);
        let login = r.cookie("lf_login").unwrap();
        let csrf = csrf_field(&r.text()).unwrap();
        s.post_form(
            "/login",
            Some(&login),
            &format!("csrf={}&token={}", enc(&csrf), enc(tok)),
        )
    };
    let spaced = attempt("a b");
    let unknown = attempt("tok-unknown");
    let empty = attempt("");
    for r in [&spaced, &unknown, &empty] {
        assert_eq!(r.status, 200);
        assert!(r.text().contains("Sign-in did not complete."));
        assert!(r.cookie("lf_session").is_none());
    }
    assert_eq!(mask_csrf(&spaced.text()), mask_csrf(&unknown.text()));
    assert_eq!(mask_csrf(&spaced.text()), mask_csrf(&empty.text()));
}

#[test]
fn loopback_cookie_names_carry_the_port() {
    let a = alice_srv();
    let b = alice_srv();
    let ca = a.sign_in(ALICE);
    let cb = b.sign_in(BOB);
    let pa = a.addr.rsplit(':').next().unwrap();
    let pb = b.addr.rsplit(':').next().unwrap();
    assert!(ca.starts_with(&format!("lf_session_{pa}=")));
    assert!(cb.starts_with(&format!("lf_session_{pb}=")));
    // One browser jar sends both cookies to both hosts.
    let jar = format!("{ca}; {cb}");
    let ta = a.get("/search", Some(&jar), &[]).text();
    let tb = b.get("/search", Some(&jar), &[]).text();
    assert!(ta.contains(
        "<span class=\"principal\" title=\"alice@example.test\">alice@example.test</span>"
    ));
    assert!(
        tb.contains("<span class=\"principal\" title=\"bob@example.test\">bob@example.test</span>")
    );
    // Signing out of one leaves the other.
    let csrf = csrf_field(&ta).unwrap();
    assert_eq!(
        a.post_form("/logout", Some(&jar), &format!("csrf={}", enc(&csrf)))
            .status,
        303
    );
    assert_eq!(a.get("/search", Some(&jar), &[]).status, 303);
    assert_eq!(b.get("/search", Some(&jar), &[]).status, 200);
    // A duplicated cookie name is no session at all (fail closed).
    let dup = format!("{cb}; {cb}");
    assert_eq!(b.get("/search", Some(&dup), &[]).status, 303);
}

// ------------------------------------------- OIDC mode over a fake provider

/// A [`CodeFlow`] whose token endpoint can be made to hang: `exchange`
/// waits while the gate is closed, then returns `token`.
#[derive(Debug)]
struct FakeFlow {
    token: String,
    closed: Mutex<bool>,
    cv: Condvar,
    running: AtomicUsize,
    peak: AtomicUsize,
    bound_full: AtomicUsize,
    outcomes: Mutex<Vec<&'static str>>,
    authorize: Mutex<Vec<String>>,
    /// The server's runtime, known from the first sign-in that ended.
    runtime: OnceLock<tokio::runtime::Handle>,
}

impl FakeFlow {
    fn new(token: &str) -> Arc<FakeFlow> {
        Arc::new(FakeFlow {
            token: token.into(),
            closed: Mutex::new(false),
            cv: Condvar::new(),
            running: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            bound_full: AtomicUsize::new(0),
            outcomes: Mutex::new(Vec::new()),
            authorize: Mutex::new(Vec::new()),
            runtime: OnceLock::new(),
        })
    }
    fn hang(&self, on: bool) {
        *self.closed.lock().unwrap() = on;
        self.cv.notify_all();
    }
    /// The tasks of the server's runtime that have not ended: one for each
    /// open connection, and whatever a request left behind.
    fn tasks(&self) -> usize {
        let rt = self.runtime.get().expect("no sign-in has ended yet");
        rt.metrics().num_alive_tasks()
    }
    fn count(&self, outcome: &str) -> usize {
        self.outcomes
            .lock()
            .unwrap()
            .iter()
            .filter(|o| **o == outcome)
            .count()
    }
}

impl CodeFlow for FakeFlow {
    fn authorize_url(&self, a: &AuthRequest<'_>) -> Option<String> {
        let u = format!(
            "https://idp.example.test/auth?state={}{}",
            a.state,
            if a.prompt_login { "&prompt=login" } else { "" }
        );
        if !a.state.is_empty() {
            self.authorize.lock().unwrap().push(u.clone());
        }
        Some(u)
    }
    fn form_action_origin(&self) -> Option<String> {
        Some("https://idp.example.test".into())
    }
    fn end_session_url(&self, _post_logout_redirect_uri: &str) -> Option<String> {
        None
    }
    fn exchange(
        &self,
        _t: &TokenRequest<'_>,
    ) -> Result<lanternfish_server::web::login::Exchanged, ()> {
        let n = self.running.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(n, Ordering::SeqCst);
        let mut c = self.closed.lock().unwrap();
        while *c {
            c = self.cv.wait(c).unwrap();
        }
        drop(c);
        self.running.fetch_sub(1, Ordering::SeqCst);
        Ok(lanternfish_server::web::login::Exchanged {
            access_token: lanternfish_server::web::session::Secret::new(&self.token),
            id_token: None,
        })
    }
    fn observe(&self, outcome: LoginOutcome) {
        self.runtime.get_or_init(tokio::runtime::Handle::current);
        self.outcomes.lock().unwrap().push(outcome.as_str());
    }
    fn exchange_bound_full(&self) {
        self.bound_full.fetch_add(1, Ordering::SeqCst);
    }
}

/// A UI in OIDC mode over `flow`, with `exchanges` concurrent code
/// exchanges and a blocking pool of `blocking` threads; what each answer
/// took is recorded in `answers`.
fn oidc_srv(flow: &Arc<FakeFlow>, exchanges: usize, blocking: usize, answers: &Answers) -> Srv {
    let cf: Arc<dyn CodeFlow> = flow.clone();
    serve_wrapped(
        core(),
        tokens(),
        None,
        |c| {
            let ui = c.ui.as_mut().unwrap();
            ui.code_flow = Some(cf);
            ui.max_concurrent_exchanges = exchanges;
        },
        Some(blocking),
        |app| answers.watch(app),
    )
}

/// `GET /login`: the pending cookie (`name=value`) and the `state`.
fn oidc_start(s: &Srv) -> (String, String) {
    let r = s.get("/login", None, &[]);
    assert_eq!(r.status, 303, "{}", r.text());
    let loc = r.header("location").unwrap();
    let state = loc.split("state=").nth(1).unwrap();
    let state = state.split('&').next().unwrap().to_string();
    (r.cookie("lf_login").expect("pending cookie"), state)
}

/// M1: while the provider hangs, unauthenticated callbacks hold at most
/// `max_concurrent_exchanges` blocking threads; the rest fail at once
/// with the `exchange` outcome, and an unrelated API call and a signed-in
/// page stay fast.
#[test]
fn hung_code_exchanges_do_not_starve_other_requests() {
    let flow = FakeFlow::new(ALICE);
    // 4 blocking threads, at most 2 of them for code exchanges.
    let answers = Answers::default();
    let s = oidc_srv(&flow, 2, 4, &answers);
    let (c, st) = oidc_start(&s);
    let r = s.get(&format!("/auth/callback?code=x&state={st}"), Some(&c), &[]);
    assert_eq!(r.status, 303, "{}", r.text());
    let session = r.cookie("lf_session").unwrap();

    flow.hang(true);
    let pending: Vec<(String, String)> = (0..6).map(|_| oidc_start(&s)).collect();
    let callbacks: Vec<_> = pending
        .into_iter()
        .map(|(c, st)| {
            let (addr, host) = (s.addr.clone(), s.host.clone());
            std::thread::spawn(move || {
                raw(
                    &addr,
                    "GET",
                    &format!("/auth/callback?code=x&state={st}"),
                    &[("Host", &host), ("Cookie", &c)],
                    b"",
                )
            })
        })
        .collect();
    // Both slots are taken, and the other four callbacks have a moment to be
    // answered while the two exchanges hang. All limits are counted in
    // ticks, as the machine gives them to this process.
    let ticks = Ticks::start();
    while flow.running.load(Ordering::SeqCst) < 2 {
        assert!(
            ticks.elapsed() < Duration::from_secs(10),
            "exchanges started"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let done = || callbacks.iter().filter(|h| h.is_finished()).count();
    let ticks = Ticks::start();
    while done() < 4 && ticks.elapsed() < Duration::from_millis(300) {
        std::thread::sleep(Duration::from_millis(5));
    }

    // An agent's tool call and a signed-in page, while the exchanges hang.
    // Each is answered within two seconds; a starved one is not answered at
    // all.
    type Call = Arc<dyn Fn() -> u16 + Send + Sync>;
    let timed = |f: &Call| {
        let (tx, rx) = std::sync::mpsc::channel();
        let f = f.clone();
        let t = Ticks::start();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        loop {
            let got = rx.recv_timeout(Duration::from_millis(5));
            let took = t.elapsed();
            if took >= Duration::from_secs(2) {
                return Err(format!("not answered in time: {took:?}"));
            }
            match got {
                Ok(status) => return Ok(status),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(e) => return Err(e.to_string()),
            }
        }
    };
    let (addr, auth) = (s.addr.clone(), format!("Bearer {ALICE}"));
    let api_host = s.host.clone();
    let api_call: Call = Arc::new(move || {
        raw(
            &addr,
            "POST",
            "/v1/tools/search_code",
            &[
                ("Host", &api_host),
                ("Authorization", &auth),
                ("Content-Type", "application/json"),
            ],
            br#"{"query": "healthHandler", "refs": ["refs/**"]}"#,
        )
        .status
    });
    let (addr, host, cookie) = (s.addr.clone(), s.host.clone(), session.clone());
    let page_call: Call = Arc::new(move || {
        raw(
            &addr,
            "GET",
            "/search?q=healthHandler",
            &[("Host", &host), ("Cookie", &cookie)],
            b"",
        )
        .status
    });
    // Nothing else is asked of the server before the first ones: a refusal
    // may return at once and leave a task that blocks the runtime, and a
    // request that nobody times would hide that.
    let mut calls = vec![timed(&api_call), timed(&page_call)];
    let done_early = done();
    // Such a task may also block later. So the calls go on until the runtime
    // has no task but the connections of the two exchanges that hang, and
    // for a second at least, for what is not a task of the runtime.
    const HUNG: usize = 2;
    let ticks = Ticks::start();
    let mut tasks = flow.tasks();
    while calls.iter().all(|c| *c == Ok(200))
        && ticks.elapsed() < Duration::from_secs(20)
        && (calls.len() < 40 || tasks > HUNG || ticks.elapsed() < Duration::from_secs(1))
    {
        calls.extend([timed(&api_call), timed(&page_call)]);
        // The connection just answered has a moment to end its task.
        std::thread::sleep(Duration::from_millis(5));
        tasks = flow.tasks();
    }

    // Every slot is still held, and each refusal was ready the first time
    // its future was polled: it waited neither for a slot nor for a timer.
    // Callbacks refused for want of a pending sign-in are the measure for
    // one that blocks its thread instead.
    let refused = answers.take("/auth/callback", 400);
    for _ in 0..20 {
        let r = s.get("/auth/callback?code=x&state=none", None, &[]);
        assert_eq!(r.status, 400, "{}", r.text());
    }
    let others = answers.take("/auth/callback", 400);
    let peak = flow.peak.load(Ordering::SeqCst);
    flow.hang(false);
    let bad = calls.iter().position(|c| *c != Ok(200));
    assert!(
        bad.is_none(),
        "starved or slowed by hung code exchanges: call {bad:?}, {:?}",
        calls.last()
    );
    assert!(calls.len() >= 40, "only {} calls", calls.len());
    assert_eq!(tasks, HUNG, "tasks left, with two exchanges hanging");
    assert_eq!(peak, 2, "exchanges at once");
    assert_eq!(done_early, 4, "callbacks past the bound answered at once");
    assert_eq!(refused.len(), 4);
    assert_at_once(&refused, &others);

    let answers: Vec<Resp> = callbacks.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(answers.iter().filter(|r| r.status == 303).count(), 2);
    let refused: Vec<&Resp> = answers.iter().filter(|r| r.status == 400).collect();
    assert_eq!(refused.len(), 4);
    assert!(
        refused
            .iter()
            .all(|r| r.text().contains("Sign-in did not complete"))
    );
    assert_eq!(flow.count("exchange"), 4);
    assert_eq!(flow.count("no_pending"), 20);
    assert_eq!(flow.bound_full.load(Ordering::SeqCst), 4, "told apart");
    assert_eq!(flow.count("ok"), 3);
    // The permits came back.
    let (c, st) = oidc_start(&s);
    let r = s.get(&format!("/auth/callback?code=x&state={st}"), Some(&c), &[]);
    assert_eq!(r.status, 303, "{}", r.text());
}

/// Live check U7: `/login?signed_out=1` does not tell a browser that still
/// holds a live session that it is signed out.
#[test]
fn signed_out_page_only_without_a_session() {
    let s = alice_srv();
    let c = s.sign_in(ALICE);
    let r = s.get("/login?signed_out=1", Some(&c), &[]);
    assert_eq!(r.status, 303, "{}", r.text());
    assert_eq!(r.header("location"), Some("/search"));
    let r = s.get("/login?signed_out=1", None, &[]);
    assert_eq!(r.status, 200);
    assert!(r.text().contains("You are signed out of lanternfish."));
}

/// B4: the static sign-in's redirect puts `#L<a>` back from `lines=`;
/// without `lines` there is no fragment.
#[test]
fn sign_in_restores_the_line_fragment() {
    let s = alice_srv();
    for (back, want) in [
        (
            "/file?repo=fixtures%2Falpha&path=README.md&lines=4-19",
            "/file?repo=fixtures%2Falpha&path=README.md&lines=4-19#L4",
        ),
        (
            "/file?repo=fixtures%2Falpha&path=README.md&lines=7",
            "/file?repo=fixtures%2Falpha&path=README.md&lines=7#L7",
        ),
        (
            "/file?repo=fixtures%2Falpha&path=README.md",
            "/file?repo=fixtures%2Falpha&path=README.md",
        ),
        ("/search?q=lines", "/search?q=lines"),
    ] {
        // The signed-out page sends the browser to /login with the URL.
        let r = s.get(back, None, &[]);
        assert_eq!(r.status, 303);
        let login = r.header("location").unwrap().to_string();
        assert!(login.starts_with("/login?return_to="), "{login}");
        let r = s.get(&login, None, &[]);
        assert_eq!(r.status, 200);
        let pending = r.cookie("lf_login").unwrap();
        let csrf = csrf_field(&r.text()).unwrap();
        let r = s.post_form(
            "/login",
            Some(&pending),
            &format!("csrf={}&token={}", enc(&csrf), enc(ALICE)),
        );
        assert_eq!(r.status, 303, "{}", r.text());
        assert_eq!(r.header("location"), Some(want), "{back}");
    }
}
