//! RFC 9728 protected resource metadata and the 401 challenge that names
//! it (design p5-server §9.1), in process on `127.0.0.1:0` over the
//! fixtures, with the serving router (API only, and with the web UI
//! merged) and the not-ready router:
//! - the document is served unauthenticated at the RFC 9728 path-inserted
//!   location only, the same bytes whatever the caller sends (`Host`,
//!   forwarding headers, `Origin`, a refused or a valid token), to GET and
//!   to HEAD (same head, no body), and holds `resource` and
//!   `authorization_servers` only; the root
//!   `/.well-known/oauth-protected-resource`, which names another resource
//!   (RFC 9728 §3.3), answers as any unknown path;
//! - every 401 is byte-identical (status, headers but `date`, body) across
//!   failure causes, routes and targets (a visible, an invisible and a
//!   nonexistent repository), and carries the configured challenge;
//! - the not-ready router answers both exactly as the serving one;
//! - without the setting, the paths answer as any unknown path and the
//!   challenge is plain `Bearer`.

#[path = "support/web.rs"]
mod web;

use std::sync::Arc;

use lanternfish_server::http::{HttpConfig, not_ready_router};
use lanternfish_server::resource_meta::ResourceMetadata;
use lanternfish_server::toolset::Toolset;
use serde_json::{Value, json};
use web::*;

const RESOURCE: &str = "https://search.example.test/mcp";
const ISS: &str = "https://idp.example.test/realms/r";
const META_PATH: &str = "/.well-known/oauth-protected-resource/mcp";
const ROOT_PATH: &str = "/.well-known/oauth-protected-resource";

fn meta() -> Arc<ResourceMetadata> {
    Arc::new(ResourceMetadata::new(RESOURCE, ISS).unwrap())
}

/// The not-ready router on `127.0.0.1:0`.
fn serve_not_ready(cfg: HttpConfig) -> String {
    let app = not_ready_router(Toolset::default(), tokens(), &cfg);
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

/// `(status, headers without date, body)`.
type Seen = (u16, Vec<(String, String)>, Vec<u8>);

fn seen(r: Resp) -> Seen {
    let hs = r
        .headers
        .into_iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v))
        .filter(|(k, _)| k != "date")
        .collect();
    (r.status, hs, r.body)
}

fn header<'a>(s: &'a Seen, name: &str) -> Option<&'a str> {
    s.1.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
}

/// `s` with its headers sorted. The HTTP stack orders `connection` and
/// `content-length` differently on some routes (a nested service against
/// a route); the order depends on the route alone, never on the cause or
/// the target, which the per-route comparison below checks exactly.
fn sorted(mut s: Seen) -> Seen {
    s.1.sort();
    s
}

/// Every refused request: causes × routes × targets. Each must be the
/// same 401: byte for byte (header order included) within a route, and
/// the same status, header set and body across routes. Returns it with
/// sorted headers.
fn uniform_401(addr: &str) -> Seen {
    let mut all: Vec<(String, &'static str, Seen)> = Vec::new();
    let targets = [
        json!({"repo": "fixtures/alpha"}),
        // bob cannot see it; nobody here is authenticated anyway.
        json!({"repo": "fixtures/alpha-fork"}),
        json!({"repo": "fixtures/does-not-exist"}),
    ];
    for auth in [
        None,
        Some("Bearer nope"),
        Some("Basic YWxpY2U6eA=="),
        Some("Bearer"),
        Some("bearer tok-alice-0123456789-x"),
    ] {
        let mut hs = vec![
            ("Host", "127.0.0.1"),
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
        ];
        if let Some(a) = auth {
            hs.push(("Authorization", a));
        }
        for t in &targets {
            let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                              "params": {"name": "list_refs", "arguments": t}});
            for (method, path, body) in [
                ("POST", "/v1/tools/list_refs", t.to_string()),
                ("POST", "/mcp", call.to_string()),
                ("POST", "/api/search", json!({"Q": "x"}).to_string()),
                ("GET", "/v1/identity", String::new()),
                ("GET", "/no-such-path-7f3a", String::new()),
                (
                    "GET",
                    "/.well-known/oauth-authorization-server",
                    String::new(),
                ),
                (
                    "GET",
                    "/.well-known/oauth-protected-resource/other",
                    String::new(),
                ),
                ("GET", ROOT_PATH, String::new()),
            ] {
                let r = seen(raw(addr, method, path, &hs, body.as_bytes()));
                all.push((format!("{auth:?} {method} {path} {t}"), path, r));
            }
        }
    }
    let first = sorted(all[0].2.clone());
    assert_eq!(first.0, 401);
    for (what, path, s) in &all {
        let route_first = &all.iter().find(|x| x.1 == *path).unwrap().2;
        assert_eq!(s, route_first, "{what}");
        assert_eq!(sorted(s.clone()), first, "{what}");
    }
    first
}

/// The document under hostile and ordinary request headers; every answer
/// the same, and HEAD the same head with no body. Returns it.
fn document(addr: &str) -> Seen {
    let mut all = Vec::new();
    let mut heads = Vec::new();
    {
        let path = META_PATH;
        for hs in [
            vec![("Host", "127.0.0.1")],
            vec![("Host", "evil.example")],
            vec![("Host", "search.example.test")],
            vec![
                ("Host", "127.0.0.1"),
                ("X-Forwarded-Host", "evil.example"),
                ("X-Forwarded-Proto", "http"),
                ("Forwarded", "host=evil.example;proto=http"),
                ("Origin", "http://evil.example"),
            ],
            vec![("Host", "127.0.0.1"), ("Authorization", "Bearer nope")],
            vec![
                ("Host", "127.0.0.1"),
                ("Authorization", "Bearer tok-alice-0123456789"),
            ],
        ] {
            let r = seen(raw(addr, "GET", path, &hs, b""));
            all.push((format!("{path} {hs:?}"), r));
            let r = seen(raw(addr, "HEAD", path, &hs, b""));
            heads.push((format!("HEAD {path} {hs:?}"), r));
        }
    }
    let first = all[0].1.clone();
    for (what, s) in &all {
        assert_eq!(s, &first, "{what}");
    }
    // HEAD: the GET's status and headers (`content-length` included), no
    // body.
    for (what, s) in &heads {
        assert_eq!(s, &(first.0, first.1.clone(), Vec::new()), "{what}");
    }
    assert_eq!(first.0, 200);
    assert_eq!(header(&first, "content-type"), Some("application/json"));
    let v: Value = serde_json::from_slice(&first.2).unwrap();
    assert_eq!(
        v,
        json!({"resource": RESOURCE, "authorization_servers": [ISS]})
    );
    first
}

#[test]
fn metadata_and_challenge_serving_and_not_ready() {
    let m = meta();
    let want_challenge =
        format!("Bearer resource_metadata=\"https://search.example.test{META_PATH}\"");
    assert_eq!(m.challenge().to_str().unwrap(), want_challenge);

    // API only.
    let api = serve(core(), tokens(), None, |c| {
        c.ui = None;
        c.resource_metadata = Some(m.clone());
    });
    let api_401 = uniform_401(&api.addr);
    assert_eq!(
        header(&api_401, "www-authenticate"),
        Some(want_challenge.as_str())
    );
    let api_doc = document(&api.addr);

    // Not ready: the same 401 and the same document.
    let nr = serve_not_ready(HttpConfig {
        resource_metadata: Some(m.clone()),
        ..HttpConfig::default()
    });
    assert_eq!(uniform_401(&nr), api_401);
    assert_eq!(document(&nr), api_doc);

    // With the web UI merged: the API's unknown-path answers are kept
    // (design web-ui §2.4), so the 401 and the document are unchanged.
    let ui = serve(core(), tokens(), None, |c| {
        c.resource_metadata = Some(m.clone());
    });
    let ui_401 = uniform_401(&ui.addr);
    assert_eq!(
        header(&ui_401, "www-authenticate"),
        Some(want_challenge.as_str())
    );
    assert_eq!(document(&ui.addr).2, api_doc.2);

    // Only GET and HEAD (checked in `document`) reach it; a POST is the
    // usual 405.
    let r = raw(&api.addr, "POST", META_PATH, &[("Host", "127.0.0.1")], b"");
    assert_eq!(r.status, 405);
}

#[test]
fn without_the_setting_nothing_is_advertised() {
    let api = serve(core(), tokens(), None, |c| c.ui = None);
    let refused = uniform_401(&api.addr);
    assert_eq!(header(&refused, "www-authenticate"), Some("Bearer"));
    for auth in [
        None,
        Some("Bearer nope"),
        Some("Bearer tok-alice-0123456789"),
    ] {
        let mut hs = vec![("Host", "127.0.0.1")];
        if let Some(a) = auth {
            hs.push(("Authorization", a));
        }
        let unknown = seen(raw(&api.addr, "GET", "/no-such-path-7f3a", &hs, b""));
        for path in [META_PATH, ROOT_PATH] {
            assert_eq!(
                seen(raw(&api.addr, "GET", path, &hs, b"")),
                unknown,
                "{path} {auth:?}"
            );
        }
    }
    let nr = serve_not_ready(HttpConfig::default());
    assert_eq!(uniform_401(&nr), refused);
}

/// The `access-control-*` headers of `s`.
fn cors(s: &Seen) -> Vec<(String, String)> {
    s.1.iter()
        .filter(|(k, _)| k.starts_with("access-control-"))
        .cloned()
        .collect()
}

/// D54: the metadata document, and only it, is readable from any origin
/// (`*`, no credentials), and answers its preflight.
#[test]
fn cors_on_the_metadata_document_only() {
    let m = meta();
    let api = serve(core(), tokens(), None, |c| {
        c.ui = None;
        c.resource_metadata = Some(m.clone());
    });
    let nr = serve_not_ready(HttpConfig {
        resource_metadata: Some(m.clone()),
        ..HttpConfig::default()
    });
    let host = ("Host", "127.0.0.1");
    for addr in [&api.addr, &nr] {
        // GET and HEAD: `*`, and nothing that allows credentials.
        for method in ["GET", "HEAD"] {
            let hs = [host, ("Origin", "https://app.example.test")];
            let r = seen(raw(addr, method, META_PATH, &hs, b""));
            assert_eq!(r.0, 200);
            assert_eq!(
                cors(&r),
                vec![("access-control-allow-origin".to_string(), "*".to_string())],
                "{method}"
            );
        }
        // The preflight: any origin, GET only, no credentials, same bytes
        // whatever the request asks for.
        let a = seen(raw(
            addr,
            "OPTIONS",
            META_PATH,
            &[
                host,
                ("Origin", "https://app.example.test"),
                ("Access-Control-Request-Method", "GET"),
                ("Access-Control-Request-Headers", "authorization"),
            ],
            b"",
        ));
        let b = seen(raw(
            addr,
            "OPTIONS",
            META_PATH,
            &[
                host,
                ("Origin", "http://evil.example"),
                ("Access-Control-Request-Method", "DELETE"),
            ],
            b"",
        ));
        assert_eq!(a, b);
        assert_eq!(a.0, 204);
        assert!(a.2.is_empty());
        assert_eq!(header(&a, "access-control-allow-origin"), Some("*"));
        assert_eq!(
            header(&a, "access-control-allow-methods"),
            Some("GET, HEAD, OPTIONS")
        );
        assert!(
            header(&a, "access-control-allow-headers")
                .unwrap()
                .contains("Authorization")
        );
        assert_eq!(header(&a, "access-control-allow-credentials"), None);
        // No other route has any CORS header, with or without a token, on
        // GET, POST or a preflight; an unknown path and the root metadata
        // path included.
        for method in ["GET", "POST", "OPTIONS"] {
            for path in [
                "/healthz",
                "/v1/identity",
                "/v1/tools/list_refs",
                "/mcp",
                ROOT_PATH,
                "/no-such-path-7f3a",
            ] {
                for auth in [
                    None,
                    Some("Bearer nope"),
                    Some("Bearer tok-alice-0123456789"),
                ] {
                    let mut hs = vec![host, ("Origin", "https://app.example.test")];
                    if let Some(a) = auth {
                        hs.push(("Authorization", a));
                    }
                    let r = seen(raw(addr, method, path, &hs, b""));
                    assert!(cors(&r).is_empty(), "{method} {path} {auth:?}: {r:?}");
                }
            }
        }
    }
}
