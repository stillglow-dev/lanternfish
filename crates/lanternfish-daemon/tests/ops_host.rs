//! R129: the operator listener's `Host` check (threat model N15, O4, N7).
//! Without `ops.token` the listener is on loopback (config rule) and was
//! guarded by nothing, so a page the operator opens could rebind its name
//! to `127.0.0.1` and read `/readyz` and `/metrics`. Tokenless, R128's
//! `Host` layer (the loopback names and the bound address) guards every
//! ops route but `/healthz`, which `lanternfish-daemon healthcheck` and
//! the image's `HEALTHCHECK` probe. With a token, the token is the gate.

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use lanternfish_daemon::ops::{self, OpsSource};

struct Src;

impl OpsSource for Src {
    fn serving_generation(&self) -> Option<u64> {
        Some(7)
    }
    fn store_ok(&self) -> bool {
        true
    }
    fn perm_stats(&self) -> (u64, u64, u64) {
        (0, 0, 0)
    }
    fn refresh_failing_s(&self) -> Option<u64> {
        None
    }
}

const TOKEN: &str = "ops-token-r129-0123456789abcdef0123";
const REFUSAL: &str = r#"{"error":{"code":"forbidden_host"}}"#;

/// An ops router served on `127.0.0.1:0`, built as `run` builds it for
/// a listener on `listen_ip`. The runtime lives as long as the value.
struct Ops {
    addr: SocketAddr,
    _rt: tokio::runtime::Runtime,
}

fn serve(token: Option<&str>, listen_ip: IpAddr) -> Ops {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let app = ops::router(Arc::new(Src), token, Some(listen_ip));
    let l = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let addr = l.local_addr().unwrap();
    rt.spawn(async move { axum::serve(l, app).await });
    Ops { addr, _rt: rt }
}

fn loopback() -> IpAddr {
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

/// One raw HTTP/1.1 request: `target` as written, each of `hosts` as a
/// `Host` header (none when empty). Returns the status and the body.
fn get(o: &Ops, target: &str, hosts: &[&str], token: Option<&str>) -> (u16, String) {
    let mut s = TcpStream::connect(o.addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut req = format!("GET {target} HTTP/1.1\r\n");
    for h in hosts {
        req.push_str(&format!("Host: {h}\r\n"));
    }
    if let Some(t) = token {
        req.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    req.push_str("Connection: close\r\n\r\n");
    s.write_all(req.as_bytes()).unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).unwrap();
    let text = String::from_utf8_lossy(&buf).into_owned();
    let status = text
        .split(' ')
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    (status, body)
}

/// The shapes R128 refuses on the query listener, with the port filled in.
fn foreign_hosts(port: u16) -> Vec<(String, Vec<String>)> {
    let p = port;
    let one = |h: String| vec![h];
    let mut v: Vec<(String, Vec<String>)> = [
        "evil.test".to_string(),
        format!("evil.test:{p}"),
        "localhost.".into(),
        format!("localhost.:{p}"),
        "127.0.0.2".into(),
        format!("0.0.0.0:{p}"),
        format!("alice@localhost:{p}"),
        "127.0.0.1:notaport".into(),
        "localhost:".into(),
        "localhost:99999".into(),
        String::new(),
    ]
    .into_iter()
    .map(|h| ("".to_string(), one(h)))
    .collect();
    v.push(("".into(), vec![]));
    v.push((
        "".into(),
        vec![format!("localhost:{p}"), "evil.test".into()],
    ));
    v.push((
        "".into(),
        vec!["evil.test".into(), format!("localhost:{p}")],
    ));
    v.push(("http://evil.test".into(), vec![format!("127.0.0.1:{p}")]));
    v
}

#[test]
fn tokenless_loopback_ops_refuses_a_foreign_host() {
    let o = serve(None, loopback());
    let mut wrong = Vec::new();
    for path in ["/readyz", "/metrics", "/nope"] {
        for (prefix, hosts) in foreign_hosts(o.addr.port()) {
            let target = format!("{prefix}{path}");
            let hs: Vec<&str> = hosts.iter().map(String::as_str).collect();
            let (status, body) = get(&o, &target, &hs, None);
            if status != 403 || body != REFUSAL {
                wrong.push(format!(
                    "{target} Host={hosts:?} -> {status} {:.60}",
                    body.replace('\n', " ")
                ));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} requests with a foreign Host were not refused, e.g.\n{}",
        wrong.len(),
        wrong[..wrong.len().min(6)].join("\n")
    );
}

#[test]
fn tokenless_loopback_ops_accepts_the_loopback_names() {
    let o = serve(None, loopback());
    let p = o.addr.port();
    let mut wrong = Vec::new();
    for host in [
        "localhost".to_string(),
        format!("localhost:{p}"),
        "LocalHost".into(),
        "127.0.0.1".into(),
        format!("127.0.0.1:{p}"),
        "[::1]".into(),
        format!("[::1]:{p}"),
    ] {
        for (path, want) in [("/readyz", "\"ready\""), ("/metrics", "lf_")] {
            let (status, body) = get(&o, path, &[&host], None);
            if status != 200 || !body.contains(want) {
                wrong.push(format!("{path} Host={host} -> {status} {body:.60}"));
            }
        }
        let (status, _) = get(&o, &format!("http://{host}/readyz"), &[&host], None);
        if status != 200 {
            wrong.push(format!("absolute-form /readyz Host={host} -> {status}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// An ops listener on another loopback address (`127.0.0.2`) answers its
/// own address, which is what `curl http://127.0.0.2:PORT/metrics` sends.
#[test]
fn tokenless_ops_accepts_its_own_listen_address() {
    let o = serve(None, IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)));
    let p = o.addr.port();
    for host in ["127.0.0.2".to_string(), format!("127.0.0.2:{p}")] {
        assert_eq!(get(&o, "/metrics", &[&host], None).0, 200, "{host}");
    }
    assert_eq!(get(&o, "/metrics", &["evil.test"], None).0, 403);
}

/// `/healthz` stays outside the check, as on the query listener: the
/// `healthcheck` probe sends `Host: <probe address>`, and any `Host` (or
/// none) gets the same `ok`.
#[test]
fn ops_healthz_answers_any_host() {
    for token in [None, Some(TOKEN)] {
        let o = serve(token, loopback());
        let want = get(&o, "/healthz", &["127.0.0.1"], None);
        assert_eq!(want, (200, "ok".to_string()));
        for hosts in [vec!["evil.test"], vec![], vec!["a", "b"], vec!["0.0.0.0"]] {
            assert_eq!(get(&o, "/healthz", &hosts, None), want, "{hosts:?}");
        }
        ops::probe_healthz(o.addr, Duration::from_secs(5)).unwrap();
    }
}

/// With `ops.token`, the token is the gate: a scraper reaching a
/// non-loopback `ops.listen` by a name of its own keeps working, and
/// without the token every `Host` gets the same 401.
#[test]
fn token_ops_takes_any_host_with_the_token() {
    let o = serve(Some(TOKEN), IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)));
    for host in ["lanternfish-ops:18766", "10.0.0.5:18766", "localhost"] {
        for path in ["/readyz", "/metrics"] {
            assert_eq!(get(&o, path, &[host], Some(TOKEN)).0, 200, "{path} {host}");
            assert_eq!(
                get(&o, path, &[host], None),
                (401, String::new()),
                "{path} {host}"
            );
            assert_eq!(
                get(&o, path, &[host], Some("wrong")).0,
                401,
                "{path} {host}"
            );
        }
    }
}
