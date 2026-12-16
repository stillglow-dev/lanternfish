//! R128: the server's `Host` allowlist now guards `/v1/tools/*` as well as
//! `/mcp`. `lfrg` and the `lfrg mcp` bridge send the `Host` of the server
//! URL they are given (plain http only to a loopback address, never
//! `localhost`: the client's own rule). Against the real router, the bind
//! address (`127.0.0.1:PORT`) still works on both paths, and a server
//! whose allowlist leaves that address out refuses both.

mod support;

use lanternfish_server::http::HttpConfig;
use serde_json::{Value, json};
use support::*;

const INIT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#;
const INITIALIZED: &str = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
const CALL: &str = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"search_code","arguments":{"query":"needle"}}}"#;

/// The real router over one repo alice can read; returns the base URL.
fn real_server(cfg: HttpConfig) -> String {
    let dir = tmp();
    let m = make_corpus(
        dir.path(),
        &[(
            "h/acme/a",
            "main",
            vec![("main", vec![("a.txt", b"needle\n".to_vec())])],
        )],
    );
    let snap = build_index(&m, &dir.path().join("idx"));
    let vis = visibility(json!({"principals": {"alice": ["h/acme/*"]}}));
    let url = serve(core(&snap, vis), cfg);
    till_exit(dir);
    url
}

fn bridge(server: &str) -> Ran {
    let mut sys = Mem::default();
    sys.env.insert("LANTERNFISH_SERVER".into(), server.into());
    sys.env.insert("LANTERNFISH_TOKEN".into(), ALICE.into());
    sys.input = std::io::Cursor::new(format!("{INIT}\n{INITIALIZED}\n{CALL}\n").into_bytes());
    lfrg_with(&mut sys, &["mcp"])
}

fn lines(r: &Ran) -> Vec<Value> {
    r.out()
        .lines()
        .map(|l| serde_json::from_str(l).expect("one JSON value per line"))
        .collect()
}

#[test]
fn lfrg_and_lfrg_mcp_work_with_the_bind_address() {
    let url = real_server(HttpConfig::default());
    {
        let base = url.clone();
        let r = lfrg(&base, ALICE, false, &["needle"]);
        assert_eq!(r.code, 0, "{base}: {}", r.err());
        assert!(r.out().contains("a.txt"), "{base}: {}", r.out());
        assert!(
            r.requests
                .iter()
                .all(|(_, u, _)| u.starts_with(&format!("{base}/v1/tools/"))),
            "{:?}",
            r.requests
        );

        let r = bridge(&base);
        assert_eq!(r.code, 0, "{base}: {}", r.err());
        let l = lines(&r);
        assert_eq!(l.len(), 2, "{base}: {}", r.out());
        assert!(l[0]["result"]["protocolVersion"].is_string(), "{}", l[0]);
        assert!(l[1]["result"].to_string().contains("a.txt"), "{}", l[1]);
    }
}

#[test]
fn a_host_the_server_does_not_allow_is_refused_for_lfrg_and_lfrg_mcp() {
    // An allowlist without `127.0.0.1`: the bind address is a foreign name.
    let base = real_server(HttpConfig {
        allowed_hosts: vec!["localhost".into(), "search.example.test".into()],
        ..HttpConfig::default()
    });

    let r = lfrg(&base, ALICE, false, &["needle"]);
    assert_ne!(r.code, 0, "{}", r.out());
    assert!(!r.out().contains("a.txt"), "{}", r.out());
    assert!(r.err().contains("forbidden_host"), "{}", r.err());

    let r = bridge(&base);
    let l = lines(&r);
    assert!(!l.is_empty(), "{}", r.err());
    for (v, id) in l.iter().zip([1, 2]) {
        assert_eq!(v["id"], id, "{v}");
        assert!(v.get("result").is_none(), "{v}");
        assert!(v["error"]["code"].is_i64(), "{v}");
    }
    assert!(!r.out().contains("a.txt"), "{}", r.out());
}
