//! The MCP 2026-07-28 per-request lifecycle on the real `/mcp` route
//! (design p5-server §15 "§9.2 MCP is stateless", §21.6).
//!
//! A 2026-07-28 request has no `initialize` handshake and no session. Each
//! POST carries:
//! - the `MCP-Protocol-Version` header;
//! - `Mcp-Method` and, for `tools/call`, `Mcp-Name` (SEP-2243);
//! - `_meta` with `io.modelcontextprotocol/protocolVersion` and
//!   `io.modelcontextprotocol/clientCapabilities` (`clientInfo` optional).
//!
//! The shape is rmcp's (`transport::streamable_http_server::tower`,
//! `model::meta`), checked against the SDK source and its own tests; the
//! specification text was not read here. The 2025-06-18 handshake stays
//! covered by `e2e.rs` and `identity.rs`.
//!
//! Checks:
//! - `server/discover`, `tools/list` and `tools/call` answer without any
//!   `initialize`; the tools and instructions equal the legacy answers and
//!   the tool envelopes equal `/v1/tools`;
//! - rmcp's refusals of a malformed 2026-07-28 request (400s);
//! - authentication, the `Origin` and `Host` checks and the body cap answer
//!   byte-identically on both lifecycles;
//! - an invisible ref or repo answers as one that does not exist, and the
//!   same on both lifecycles;
//! - a body that is not JSON, or not a JSON-RPC message, answers rmcp's
//!   400 with a JSON-RPC error (3.12, D51), only after authentication and
//!   the same whoever sends it and whatever it names;
//! - the methods rmcp 3.11 and later would refuse when unadvertised keep
//!   their 3.10 empty answers, serving and not ready.

#[path = "support/golden.rs"]
mod golden;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use lanternfish_core::fixtures;
use lanternfish_core::{Engine, Manifest};
use lanternfish_index::SpikeEngine;
use lanternfish_server::http::{HttpConfig, not_ready_router};
use lanternfish_server::principal::{StaticTokens, token_hash_hex};
use lanternfish_server::toolset::{Arm, Toolset};
use serde_json::{Value, json};

const ALICE: &str = "tok-alice-0123456789";
const BOB: &str = "tok-bob-0123456789";
const V2026: &str = "2026-07-28";
const V2025: &str = "2025-06-18";

// ------------------------------------------------------------ servers

struct Server {
    child: Child,
    addr: String,
    _dir: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The binary on the fixtures index: alice sees every fixture ref; bob
/// sees neither `fixtures/alpha-fork` nor alpha's `feature-x`.
fn spawn() -> Server {
    spawn_with(&[])
}

/// [`spawn`], with more `serve` arguments (`--arm lean`, `--nav`).
fn spawn_with(more: &[&str]) -> Server {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let fx = dir.path().join("fixtures");
    let m: Manifest = fixtures::build(&fx).unwrap();
    let idx = dir.path().join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
    let tokens = dir.path().join("tokens.json");
    let t = json!({"tokens": [
        {"blake3": token_hash_hex(ALICE), "principal": {"id": "alice", "display": "alice@example.test"}},
        {"blake3": token_hash_hex(BOB), "principal": {"id": "bob", "display": "bob@example.test"}},
    ]});
    std::fs::write(&tokens, t.to_string()).unwrap();
    std::fs::set_permissions(&tokens, std::fs::Permissions::from_mode(0o600)).unwrap();
    let vis = dir.path().join("visibility.json");
    let v = json!({"principals": {
        "alice": ["fixtures/*"],
        "bob": ["fixtures/*", "!fixtures/alpha-fork", "!fixtures/alpha@refs/heads/feature-x"],
    }});
    std::fs::write(&vis, v.to_string()).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_lanternfish-server"))
        .args(["serve", "--listen", "127.0.0.1:0"])
        .arg("--manifest")
        .arg(fx.join("fixtures.manifest.json"))
        .arg("--index")
        .arg(&idx)
        .arg("--tokens")
        .arg(&tokens)
        .arg("--visibility")
        .arg(&vis)
        .args(["--allowed-origin", "http://localhost:3000"])
        .args(more)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let addr = line
        .trim()
        .strip_prefix("listening on http://")
        .unwrap_or_else(|| panic!("unexpected first line {line:?}"))
        .to_string();
    Server {
        child,
        addr,
        _dir: dir,
    }
}

/// The not-ready router of the default toolset, in process.
fn spawn_not_ready() -> String {
    let auth = Arc::new(
        StaticTokens::from_json_str(
            &json!({"tokens": [{"blake3": token_hash_hex(ALICE),
                                "principal": {"id": "alice", "display": "alice@example.test"}}]})
            .to_string(),
        )
        .unwrap(),
    );
    let app = not_ready_router(
        Toolset::new(Arm::Default, None).unwrap(),
        auth,
        &HttpConfig::default(),
    );
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            tx.send(l.local_addr().unwrap()).unwrap();
            axum::serve(l, app).await.unwrap();
        });
    });
    rx.recv().unwrap().to_string()
}

// ------------------------------------------------------------ HTTP

#[derive(Debug)]
struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Resp {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&self.body)))
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Status, the headers a client could tell apart (not `date`), body.
    fn observable(&self) -> (u16, Vec<(String, String)>, Vec<u8>) {
        let mut h: Vec<(String, String)> = self
            .headers
            .iter()
            .filter(|(k, _)| !k.eq_ignore_ascii_case("date"))
            .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
            .collect();
        h.sort();
        (self.status, h, self.body.clone())
    }
}

fn dechunk(mut b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let nl = b.windows(2).position(|w| w == b"\r\n").unwrap();
        let n = usize::from_str_radix(std::str::from_utf8(&b[..nl]).unwrap().trim(), 16).unwrap();
        b = &b[nl + 2..];
        if n == 0 {
            return out;
        }
        out.extend_from_slice(&b[..n]);
        b = &b[n + 2..];
    }
}

/// One HTTP/1.1 request with `Host: host`.
fn request(
    addr: &str,
    host: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Resp {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    s.write_all(req.as_bytes()).unwrap();
    // A server that refuses early (413) may close before the whole body is
    // written, and the peer then resets the connection: keep what arrived.
    let _ = s.write_all(body);
    let mut raw = Vec::new();
    if let Err(e) = s.read_to_end(&mut raw) {
        assert!(
            e.kind() == std::io::ErrorKind::ConnectionReset
                && raw.windows(4).any(|w| w == b"\r\n\r\n"),
            "{method} {path}: {e}"
        );
    }
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8(raw[..end].to_vec()).unwrap();
    let mut lines = head.split("\r\n");
    let status: u16 = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    let mut r = Resp {
        status,
        headers,
        body: raw[end + 4..].to_vec(),
    };
    if r.header("transfer-encoding") == Some("chunked") {
        r.body = dechunk(&r.body);
    }
    r
}

/// The per-request `_meta` of a 2026-07-28 client.
fn meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": V2026,
        "io.modelcontextprotocol/clientInfo": {"name": "lifecycle-test", "version": "1"},
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

/// A request as a 2026-07-28 client sends it: `_meta` in `params`, and the
/// `MCP-Protocol-Version`, `Mcp-Method` and (for `tools/call`) `Mcp-Name`
/// headers.
struct Modern {
    msg: Value,
    headers: Vec<(String, String)>,
}

fn modern(tok: Option<&str>, id: u64, method: &str, params: Value) -> Modern {
    let mut params = params;
    params["_meta"] = meta();
    let mut headers = vec![
        ("Content-Type".to_string(), "application/json".to_string()),
        (
            "Accept".to_string(),
            "application/json, text/event-stream".to_string(),
        ),
        ("MCP-Protocol-Version".to_string(), V2026.to_string()),
        ("Mcp-Method".to_string(), method.to_string()),
    ];
    if method == "tools/call" {
        let name = params["name"].as_str().unwrap().to_string();
        headers.push(("Mcp-Name".to_string(), name));
    }
    if let Some(t) = tok {
        headers.push(("Authorization".to_string(), format!("Bearer {t}")));
    }
    Modern {
        msg: json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        headers,
    }
}

impl Modern {
    fn without(mut self, header: &str) -> Self {
        self.headers
            .retain(|(k, _)| !k.eq_ignore_ascii_case(header));
        self
    }

    fn with(mut self, header: &str, value: &str) -> Self {
        self = self.without(header);
        self.headers.push((header.to_string(), value.to_string()));
        self
    }

    fn send_as(&self, addr: &str, host: &str, body: &[u8]) -> Resp {
        let h: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        request(addr, host, "POST", "/mcp", &h, body)
    }

    fn send(&self, addr: &str) -> Resp {
        self.send_as(addr, addr, self.msg.to_string().as_bytes())
    }
}

/// A request as the 2025-06-18 clients in `e2e.rs` and `run.py` send it
/// (after the handshake: `MCP-Protocol-Version` only).
fn legacy_headers(tok: Option<&str>, method: &str) -> Vec<(String, String)> {
    let mut h = vec![
        ("Content-Type".to_string(), "application/json".to_string()),
        (
            "Accept".to_string(),
            "application/json, text/event-stream".to_string(),
        ),
    ];
    if method != "initialize" {
        h.push(("MCP-Protocol-Version".to_string(), V2025.to_string()));
    }
    if let Some(t) = tok {
        h.push(("Authorization".to_string(), format!("Bearer {t}")));
    }
    h
}

fn legacy(tok: Option<&str>, id: u64, method: &str, params: Value) -> Modern {
    Modern {
        msg: json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        headers: legacy_headers(tok, method),
    }
}

fn http_tool(addr: &str, tok: &str, tool: &str, args: &Value) -> Value {
    let auth = format!("Bearer {tok}");
    let r = request(
        addr,
        addr,
        "POST",
        &format!("/v1/tools/{tool}"),
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        args.to_string().as_bytes(),
    );
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    r.json()
}

/// The JSON-RPC answer of a 200, with its id checked.
fn ok_json(r: &Resp, id: u64) -> Value {
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(
        r.header("content-type"),
        Some("application/json"),
        "{:?}",
        r.headers
    );
    let v = r.json();
    assert_eq!(v["id"], json!(id), "{v}");
    v
}

fn tool_call(name: &str, args: Value) -> Value {
    json!({"name": name, "arguments": args})
}

// ------------------------------------------------------------ tests

/// `server/discover`, `tools/list` and `tools/call` on a fresh server with
/// no `initialize` ever sent: the same tools, instructions and envelopes as
/// the legacy path and `/v1/tools`.
#[test]
fn tools_list_and_call_on_the_2026_07_28_lifecycle() {
    let srv = spawn();
    let addr = srv.addr.as_str();

    // Discover first: nothing before it, and no session after it.
    let d = modern(Some(ALICE), 1, "server/discover", json!({})).send(addr);
    assert!(d.header("mcp-session-id").is_none(), "{:?}", d.headers);
    let d = ok_json(&d, 1);
    let res = &d["result"];
    assert!(
        res["supportedVersions"]
            .as_array()
            .unwrap()
            .contains(&json!(V2026)),
        "{d}"
    );
    assert_eq!(res["capabilities"], json!({"tools": {}}), "{d}");
    assert_eq!(
        res["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "lanternfish"
    );

    // tools/list: no session either; the tools are the legacy ones.
    let l = modern(Some(ALICE), 2, "tools/list", json!({})).send(addr);
    assert!(l.header("mcp-session-id").is_none(), "{:?}", l.headers);
    let l = ok_json(&l, 2);
    let tools = &l["result"]["tools"];
    golden::check_golden("tools_list.json", &golden::tools_text(tools));
    let old = ok_json(
        &legacy(Some(ALICE), 2, "tools/list", json!({})).send(addr),
        2,
    );
    assert_eq!(tools, &old["result"]["tools"]);
    // Discover carries the instructions `initialize` sends.
    let init = legacy(
        Some(ALICE),
        3,
        "initialize",
        json!({"protocolVersion": V2025, "capabilities": {},
               "clientInfo": {"name": "lifecycle-test", "version": "1"}}),
    )
    .send(addr);
    let init = ok_json(&init, 3);
    assert_eq!(init["result"]["protocolVersion"], V2025);
    assert_eq!(res["instructions"], init["result"]["instructions"]);
    golden::check_golden("instructions.txt", res["instructions"].as_str().unwrap());

    // tools/call: structuredContent is the `/v1/tools` envelope, and the
    // legacy path's answer has the same content.
    let calls = [
        (
            "search_code",
            json!({"query": "healthHandler", "refs": ["refs/**"]}),
        ),
        ("glob", json!({"pattern": "**/*.go", "refs": ["refs/**"]})),
        ("list_tree", json!({"repo": "fixtures/edge", "depth": 2})),
        (
            "read_file",
            json!({"repo": "fixtures/alpha", "path": "src/main.go", "limit": 5}),
        ),
        ("list_refs", json!({"repo": "fixtures/alpha"})),
        ("explain_query", json!({"query": "healthHandler"})),
    ];
    for (i, (tool, args)) in calls.iter().enumerate() {
        let id = 10 + i as u64;
        let env = http_tool(addr, ALICE, tool, args);
        let r = modern(Some(ALICE), id, "tools/call", tool_call(tool, args.clone())).send(addr);
        let r = ok_json(&r, id);
        let new = &r["result"];
        assert_eq!(new["isError"], json!(false), "{tool}: {r}");
        assert_eq!(new["structuredContent"], env, "{tool}: transports differ");
        let o = legacy(Some(ALICE), id, "tools/call", tool_call(tool, args.clone())).send(addr);
        let o = ok_json(&o, id);
        assert_eq!(new["content"], o["result"]["content"], "{tool}");
        assert_eq!(
            new["structuredContent"], o["result"]["structuredContent"],
            "{tool}"
        );
    }

    // A tool error is an isError result on both paths.
    let bad = tool_call("read_file", json!({"repo": "fixtures/alpha"}));
    let n = ok_json(
        &modern(Some(ALICE), 30, "tools/call", bad.clone()).send(addr),
        30,
    );
    let o = ok_json(&legacy(Some(ALICE), 30, "tools/call", bad).send(addr), 30);
    assert_eq!(n["result"]["isError"], json!(true), "{n}");
    assert_eq!(
        n["result"]["structuredContent"]["error"]["code"],
        "invalid_argument"
    );
    assert_eq!(n["result"]["content"], o["result"]["content"]);
    assert_eq!(
        n["result"]["structuredContent"],
        o["result"]["structuredContent"]
    );

    // An unknown tool: the same JSON-RPC -32602 on both paths.
    let nope = tool_call("no_such_tool", json!({}));
    let n = ok_json(
        &modern(Some(ALICE), 31, "tools/call", nope.clone()).send(addr),
        31,
    );
    let o = ok_json(&legacy(Some(ALICE), 31, "tools/call", nope).send(addr), 31);
    assert_eq!(n["error"]["code"], json!(-32602), "{n}");
    assert!(n.get("result").is_none(), "{n}");
    assert_eq!(n, o);
}

/// rmcp refuses a 2026-07-28 request that lacks what that revision
/// requires, with a 400 and a JSON-RPC error, after authentication.
#[test]
fn the_2026_07_28_request_shape_is_enforced() {
    let srv = spawn();
    let addr = srv.addr.as_str();
    let call = || {
        modern(
            Some(ALICE),
            5,
            "tools/call",
            tool_call("search_code", json!({"query": "x"})),
        )
    };
    let refused = |r: Resp, code: i64, says: &str| {
        assert_eq!(
            r.status,
            400,
            "{says}: {}",
            String::from_utf8_lossy(&r.body)
        );
        let v = r.json();
        assert_eq!(v["id"], json!(5), "{v}");
        assert_eq!(v["error"]["code"], json!(code), "{v}");
        let m = v["error"]["message"].as_str().unwrap();
        assert!(m.contains(says), "{m}");
    };

    // The headers (-32020, header mismatch).
    refused(
        call().without("Mcp-Method").send(addr),
        -32020,
        "Mcp-Method",
    );
    refused(call().without("Mcp-Name").send(addr), -32020, "Mcp-Name");
    refused(
        call().with("Mcp-Name", "read_file").send(addr),
        -32020,
        "does not match",
    );
    refused(
        call().with("Mcp-Method", "tools/list").send(addr),
        -32020,
        "does not match",
    );
    refused(
        call().without("MCP-Protocol-Version").send(addr),
        -32020,
        "MCP-Protocol-Version",
    );
    // `_meta` (-32602): both required keys.
    for key in [
        "io.modelcontextprotocol/protocolVersion",
        "io.modelcontextprotocol/clientCapabilities",
    ] {
        let mut c = call();
        c.msg["params"]["_meta"]
            .as_object_mut()
            .unwrap()
            .remove(key);
        // Without the version in `_meta` the header alone selects
        // 2026-07-28, and the missing key is named.
        refused(c.send(addr), -32602, key);
    }
    let mut c = call();
    c.msg["params"].as_object_mut().unwrap().remove("_meta");
    refused(c.send(addr), -32602, "_meta");

    // The same malformed requests without a token: the uniform 401 first.
    let mut c = call().without("Mcp-Method");
    c.headers.retain(|(k, _)| k != "Authorization");
    let r = c.send(addr);
    assert_eq!(r.status, 401);
    assert_eq!(r.json(), json!({"error": {"code": "unauthorized"}}));
}

/// Version negotiation and unknown methods on the 2026-07-28 path, as
/// rmcp answers them (read from `tower.rs`, not checked against the
/// specification text): an unsupported version named in both the header
/// and `_meta` is 400 with -32022 and the supported list; a header that
/// disagrees with `_meta` is 400 with -32020; an unsupported header with no
/// version in `_meta` is rmcp's plain-text 400, not a JSON-RPC error; an
/// unknown method, and `ping`, are 404 with -32601. All after
/// authentication, and the same for alice and bob.
#[test]
fn versions_and_unknown_methods_on_the_2026_07_28_lifecycle() {
    let srv = spawn();
    let addr = srv.addr.as_str();
    let versioned = |tok: Option<&str>, header: &str, in_meta: Option<&str>| {
        let mut m = modern(tok, 5, "tools/list", json!({})).with("MCP-Protocol-Version", header);
        let meta = m.msg["params"]["_meta"].as_object_mut().unwrap();
        match in_meta {
            Some(v) => meta.insert("io.modelcontextprotocol/protocolVersion".into(), json!(v)),
            None => meta.remove("io.modelcontextprotocol/protocolVersion"),
        };
        m
    };
    let rpc_error = |r: &Resp, status: u16, code: i64| -> Value {
        let b = String::from_utf8_lossy(&r.body);
        assert_eq!(r.status, status, "{b}");
        assert_eq!(r.header("content-type"), Some("application/json"), "{b}");
        let v = r.json();
        assert_eq!(v["error"]["code"], json!(code), "{v}");
        assert!(v.get("result").is_none(), "{v}");
        v
    };
    type Make = Box<dyn Fn(Option<&str>) -> Modern>;
    let mut cases: Vec<(String, Make)> = Vec::new();

    // An unsupported version in both places: -32022 with the list.
    for v in ["1900-01-01", "2099-01-01"] {
        let r = versioned(Some(ALICE), v, Some(v)).send(addr);
        let e = rpc_error(&r, 400, -32022);
        assert_eq!(e["id"], json!(5), "{e}");
        assert_eq!(e["error"]["data"]["requested"], v, "{e}");
        let supported = e["error"]["data"]["supported"].as_array().unwrap();
        assert!(supported.contains(&json!(V2026)), "{e}");
        assert!(supported.contains(&json!(V2025)), "{e}");
        cases.push((
            format!("{v} in both"),
            Box::new(move |t| versioned(t, v, Some(v))),
        ));
    }
    // The header and `_meta` disagree: -32020, whichever is unsupported.
    for (header, in_meta) in [(V2026, "1900-01-01"), ("1900-01-01", V2026), (V2025, V2026)] {
        let r = versioned(Some(ALICE), header, Some(in_meta)).send(addr);
        let e = rpc_error(&r, 400, -32020);
        assert_eq!(e["id"], json!(5), "{e}");
        assert!(
            e["error"]["message"]
                .as_str()
                .unwrap()
                .contains("does not match"),
            "{e}"
        );
        cases.push((
            format!("header {header}, _meta {in_meta}"),
            Box::new(move |t| versioned(t, header, Some(in_meta))),
        ));
    }
    // Only the header, unsupported: rmcp's transport-level plain-text 400
    // (the same answer as on the legacy path).
    let r = versioned(Some(ALICE), "1900-01-01", None).send(addr);
    assert_eq!(r.status, 400);
    assert!(r.header("content-type").is_none(), "{:?}", r.headers);
    assert_eq!(
        String::from_utf8_lossy(&r.body),
        "Bad Request: Unsupported MCP-Protocol-Version: 1900-01-01"
    );
    let l = legacy(Some(ALICE), 5, "tools/list", json!({}))
        .with("MCP-Protocol-Version", "1900-01-01")
        .send(addr);
    assert_eq!(r.observable(), l.observable());
    cases.push((
        "header 1900-01-01 only".into(),
        Box::new(move |t| versioned(t, "1900-01-01", None)),
    ));

    // Unknown methods, and `ping`: 404 with -32601 on this path. The legacy
    // path keeps HTTP 200 (and answers `ping`).
    for method in ["foo/bar", "ping"] {
        let r = modern(Some(ALICE), 6, method, json!({})).send(addr);
        let e = rpc_error(&r, 404, -32601);
        assert_eq!(e["id"], json!(6), "{e}");
        assert_eq!(e["error"]["message"], method, "{e}");
        cases.push((
            method.into(),
            Box::new(move |t| modern(t, 6, method, json!({}))),
        ));
    }
    let o = legacy(Some(ALICE), 6, "foo/bar", json!({})).send(addr);
    rpc_error(&o, 200, -32601);
    let p = ok_json(&legacy(Some(ALICE), 6, "ping", json!({})).send(addr), 6);
    assert_eq!(p["result"], json!({}), "{p}");

    // The same for bob; without a token, the uniform 401 first.
    let unauthorized = modern(None, 2, "tools/list", json!({}))
        .send(addr)
        .observable();
    assert_eq!(unauthorized.0, 401);
    for (label, make) in &cases {
        let a = make(Some(ALICE)).send(addr).observable();
        let b = make(Some(BOB)).send(addr).observable();
        assert_eq!(a, b, "{label}");
        assert_eq!(make(None).send(addr).observable(), unauthorized, "{label}");
    }
}

/// Authentication, `Origin`, `Host` and the body cap answer byte for byte
/// the same on both lifecycles (and, for 401, as `/v1/tools`).
#[test]
fn refusals_answer_identically_on_both_lifecycles() {
    let srv = spawn();
    let addr = srv.addr.as_str();
    let list = || modern(None, 2, "tools/list", json!({}));
    let old_list = || legacy(None, 2, "tools/list", json!({}));

    // 401: missing, wrong, other-scheme and malformed credentials.
    let mut seen = Vec::new();
    for hdr in [
        None,
        Some("Bearer nope"),
        Some("Basic YWxpY2U6eA=="),
        Some("Bearer"),
        Some("Bearer  two spaces"),
    ] {
        let set = |m: Modern| match hdr {
            Some(v) => m.with("Authorization", v),
            None => m,
        };
        let n = set(list()).send(addr);
        let o = set(old_list()).send(addr);
        let c = set(modern(
            None,
            5,
            "tools/call",
            tool_call("search_code", json!({"query": "x"})),
        ))
        .send(addr);
        let mut h = vec![("Content-Type", "application/json")];
        if let Some(v) = hdr {
            h.push(("Authorization", v));
        }
        let rest = request(
            addr,
            addr,
            "POST",
            "/v1/tools/search_code",
            &h,
            br#"{"query":"x"}"#,
        );
        assert_eq!(n.status, 401, "{hdr:?}");
        assert_eq!(n.header("www-authenticate"), Some("Bearer"));
        for other in [&o, &c, &rest] {
            assert_eq!(n.observable(), other.observable(), "{hdr:?}");
        }
        seen.push(n.observable());
    }
    assert!(seen.windows(2).all(|w| w[0] == w[1]), "401s differ");

    // 403 Origin (lanternfish's middleware): before authentication, with
    // or without a valid token.
    for tok in [Some(ALICE), None] {
        let set = |m: Modern| {
            let m = m.with("Origin", "http://evil.example");
            match tok {
                Some(t) => m.with("Authorization", &format!("Bearer {t}")),
                None => m,
            }
        };
        let n = set(list()).send(addr);
        let o = set(old_list()).send(addr);
        assert_eq!(n.status, 403, "{}", String::from_utf8_lossy(&n.body));
        assert_eq!(n.json()["error"]["code"], "forbidden_origin");
        assert_eq!(n.observable(), o.observable());
    }
    // An allowed Origin passes on the new path.
    let ok = list()
        .with("Authorization", &format!("Bearer {ALICE}"))
        .with("Origin", "http://localhost:3000")
        .send(addr);
    ok_json(&ok, 2);

    // 403 Host (rmcp's DNS-rebinding check), with a valid token.
    let auth = format!("Bearer {ALICE}");
    let n = list().with("Authorization", &auth);
    let o = old_list().with("Authorization", &auth);
    let rn = n.send_as(addr, "evil.example", n.msg.to_string().as_bytes());
    let ro = o.send_as(addr, "evil.example", o.msg.to_string().as_bytes());
    assert_eq!(rn.status, 403, "{}", String::from_utf8_lossy(&rn.body));
    assert_eq!(rn.observable(), ro.observable());
    // A loopback name with the port passes (as run.py's forwarded port).
    let port = addr.rsplit_once(':').unwrap().1;
    let r = n.send_as(
        addr,
        &format!("localhost:{port}"),
        n.msg.to_string().as_bytes(),
    );
    ok_json(&r, 2);

    // 413: a body over the 64 KiB cap, refused before it is parsed.
    let mut big_n = n.msg.clone();
    big_n["params"]["pad"] = json!("x".repeat(70 << 10));
    let mut big_o = o.msg.clone();
    big_o["params"] = json!({"pad": "x".repeat(70 << 10)});
    let rn = n.send_as(addr, addr, big_n.to_string().as_bytes());
    let ro = o.send_as(addr, addr, big_o.to_string().as_bytes());
    assert_eq!(rn.status, 413);
    assert_eq!(rn.observable(), ro.observable());
    // Unauthenticated, the cap is never reached: the 401 comes first.
    let r = list().send_as(addr, addr, big_n.to_string().as_bytes());
    assert_eq!(r.status, 401);
}

/// A POST body that is not JSON, or JSON that is not a JSON-RPC message,
/// answers 400 with a JSON-RPC error: -32700 and no id when it does not
/// parse, -32600 with the body's id (if it has a usable one) when it is
/// not a message. rmcp 3.10 and 3.11 answered 415 with plain text; 3.12
/// (rust-sdk #1464) changed it and D51 accepts the change. The answer:
/// - comes only after authentication (no token: the uniform 401);
/// - is the same on both lifecycles' headers, from alice and from bob, and
///   from the not-ready router;
/// - does not depend on what the body names (a hidden, an absent and a
///   visible repo), the caller's own string aside;
/// - is limited to the body: a wrong `Content-Type` still answers 415.
#[test]
fn malformed_bodies_answer_400_after_authentication() {
    let srv = spawn();
    let addr = srv.addr.as_str();
    let not_ready = spawn_not_ready();
    let send = |addr: &str, m: Modern, body: &[u8]| m.send_as(addr, addr, body);
    let check = |r: &Resp, code: i64, id: Value, prefix: &str, body: &[u8]| {
        let b = String::from_utf8_lossy(body);
        assert_eq!(r.status, 400, "{b}: {}", String::from_utf8_lossy(&r.body));
        assert_eq!(r.header("content-type"), Some("application/json"), "{b}");
        let v = r.json();
        assert_eq!(v["jsonrpc"], "2.0", "{b}: {v}");
        assert_eq!(v["error"]["code"], json!(code), "{b}: {v}");
        assert_eq!(v.get("id").cloned().unwrap_or(Value::Null), id, "{b}: {v}");
        assert!(v.get("result").is_none(), "{b}: {v}");
        let m = v["error"]["message"].as_str().unwrap();
        assert!(m.starts_with(prefix), "{b}: {m}");
    };
    let cases: [(&[u8], i64, Value, &str); 10] = [
        (b"", -32700, Value::Null, "Parse error: "),
        (b"{", -32700, Value::Null, "Parse error: "),
        (b"not json", -32700, Value::Null, "Parse error: "),
        (
            br#"{"jsonrpc":"2.0","id":1,"method":"ping"} x"#,
            -32700,
            Value::Null,
            "Parse error: ",
        ),
        (b"null", -32600, Value::Null, "Invalid request: "),
        (b"[]", -32600, Value::Null, "Invalid request: "),
        (
            br#"{"jsonrpc":"2.0","id":3}"#,
            -32600,
            json!(3),
            "Invalid request: ",
        ),
        (
            br#"{"jsonrpc":"1.0","id":"a","method":"tools/list"}"#,
            -32600,
            json!("a"),
            "Invalid request: ",
        ),
        (
            br#"{"jsonrpc":"1.0","id":true,"method":"tools/list"}"#,
            -32600,
            Value::Null,
            "Invalid request: ",
        ),
        (
            br#"{"id":1,"method":"tools/list"}"#,
            -32600,
            json!(1),
            "Invalid request: ",
        ),
    ];
    let unauthorized = send(addr, legacy(None, 2, "tools/list", json!({})), b"{}").observable();
    assert_eq!(unauthorized.0, 401);
    for (body, code, id, prefix) in &cases {
        let a = send(addr, legacy(Some(ALICE), 2, "tools/list", json!({})), body);
        check(&a, *code, id.clone(), prefix, body);
        let others = [
            send(addr, legacy(Some(BOB), 2, "tools/list", json!({})), body),
            send(addr, modern(Some(ALICE), 2, "tools/list", json!({})), body),
            send(addr, modern(Some(BOB), 2, "tools/list", json!({})), body),
            send(
                &not_ready,
                legacy(Some(ALICE), 2, "tools/list", json!({})),
                body,
            ),
            send(
                &not_ready,
                modern(Some(ALICE), 2, "tools/list", json!({})),
                body,
            ),
        ];
        for o in &others {
            assert_eq!(
                a.observable(),
                o.observable(),
                "{}",
                String::from_utf8_lossy(body)
            );
        }
        // No token: the uniform 401, whatever the body.
        for m in [
            legacy(None, 2, "tools/list", json!({})),
            modern(None, 2, "tools/list", json!({})),
        ] {
            assert_eq!(send(addr, m, body).observable(), unauthorized);
        }
    }

    // What the body names: bob's hidden repo, an absent one and a visible
    // one answer alike (a truncated body's column moves with the caller's
    // own string, so only equal-length names compare byte for byte).
    let named = |repo: &str, truncated: bool| {
        let b = if truncated {
            format!(
                r#"{{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{{"name":"read_file","arguments":{{"repo":"{repo}"#
            )
        } else {
            json!({"jsonrpc": "1.0", "id": 4, "method": "tools/call",
                   "params": {"name": "read_file",
                              "arguments": {"repo": repo, "path": "README.md"}}})
            .to_string()
        };
        send(
            addr,
            legacy(Some(BOB), 4, "tools/call", json!({})),
            b.as_bytes(),
        )
    };
    for truncated in [false, true] {
        let hidden = named("fixtures/alpha-fork", truncated);
        let absent = named("fixtures/alpha-nope", truncated);
        let (code, id) = if truncated {
            (-32700, Value::Null)
        } else {
            (-32600, json!(4))
        };
        let prefix = if truncated {
            "Parse error: "
        } else {
            "Invalid request: "
        };
        check(&hidden, code, id, prefix, b"named");
        assert_eq!(
            hidden.observable(),
            absent.observable(),
            "truncated {truncated}"
        );
        if !truncated {
            let visible = named("fixtures/alpha", truncated);
            assert_eq!(hidden.observable(), visible.observable());
        }
    }

    // A wrong Content-Type is still rmcp's 415 with text, before the body.
    let wrong = legacy(Some(ALICE), 2, "tools/list", json!({})).with("Content-Type", "text/plain");
    let r = send(
        addr,
        wrong,
        br#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
    );
    assert_eq!(r.status, 415, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(
        String::from_utf8_lossy(&r.body),
        "Unsupported Media Type: Content-Type must be application/json"
    );
}

/// bob cannot see `fixtures/alpha-fork` or alpha's `feature-x`: on the
/// 2026-07-28 path each answers exactly as a repo or ref that does not
/// exist (the caller's own string aside), and as on the legacy path.
#[test]
fn invisible_answers_as_nonexistent_on_the_2026_07_28_lifecycle() {
    let srv = spawn();
    let addr = srv.addr.as_str();
    let pairs = [
        (
            "read_file",
            json!({"repo": "fixtures/alpha", "ref": "feature-x", "path": "src/feature_x.go"}),
            json!({"repo": "fixtures/alpha", "ref": "no-such-br", "path": "src/feature_x.go"}),
            ("feature-x", "no-such-br"),
        ),
        (
            "list_tree",
            json!({"repo": "fixtures/alpha-fork"}),
            json!({"repo": "fixtures/alpha-nope"}),
            ("fixtures/alpha-fork", "fixtures/alpha-nope"),
        ),
        (
            "list_refs",
            json!({"repo": "fixtures/alpha-fork"}),
            json!({"repo": "fixtures/alpha-nope"}),
            ("fixtures/alpha-fork", "fixtures/alpha-nope"),
        ),
    ];
    for (tool, hidden, absent, (h, a)) in pairs {
        let rh = modern(Some(BOB), 7, "tools/call", tool_call(tool, hidden.clone())).send(addr);
        let ra = modern(Some(BOB), 7, "tools/call", tool_call(tool, absent)).send(addr);
        let vh = ok_json(&rh, 7);
        assert_eq!(vh["result"]["isError"], json!(true), "{tool}: {vh}");
        // Same bytes once the caller's own string is swapped.
        let bh = String::from_utf8(rh.body.clone()).unwrap().replace(h, a);
        let ba = String::from_utf8(ra.body.clone()).unwrap();
        assert_eq!(bh, ba, "{tool}");
        assert_eq!(rh.status, ra.status);
        // And what the legacy path answers.
        let o = ok_json(
            &legacy(Some(BOB), 7, "tools/call", tool_call(tool, hidden)).send(addr),
            7,
        );
        assert_eq!(vh["result"]["content"], o["result"]["content"], "{tool}");
        assert_eq!(
            vh["result"]["structuredContent"], o["result"]["structuredContent"],
            "{tool}"
        );
    }
    // A search over every ref shows nothing of the invisible ones.
    let s = modern(
        Some(BOB),
        8,
        "tools/call",
        tool_call(
            "search_code",
            json!({"query": "retries", "refs": ["refs/**"]}),
        ),
    )
    .send(addr);
    let s = ok_json(&s, 8);
    let text = s.to_string();
    assert!(!text.contains("alpha-fork"), "{text}");
    assert!(!text.contains("feature-x"), "{text}");
}

/// `resources/list`, `resources/templates/list`, `prompts/list` and
/// `completion/complete` keep the empty answers rmcp 3.10 gave (3.11 and
/// later would answer -32601; owner question in docs/status/rmcp-upgrade.md), on both
/// lifecycles, serving and not ready. The not-ready router also answers
/// a 2026-07-28 `tools/list` and `tools/call` like the serving one.
#[test]
fn unadvertised_methods_keep_their_answers() {
    let srv = spawn();
    let ready = srv.addr.clone();
    let not_ready = spawn_not_ready();
    let cases = [
        ("resources/list", json!({}), json!({"resources": []})),
        (
            "resources/templates/list",
            json!({}),
            json!({"resourceTemplates": []}),
        ),
        ("prompts/list", json!({}), json!({"prompts": []})),
        (
            "completion/complete",
            json!({"ref": {"type": "ref/prompt", "name": "x"},
                   "argument": {"name": "a", "value": "b"}}),
            json!({"completion": {"values": []}}),
        ),
    ];
    for addr in [ready.as_str(), not_ready.as_str()] {
        for (method, params, want) in &cases {
            let o = ok_json(
                &legacy(Some(ALICE), 4, method, params.clone()).send(addr),
                4,
            );
            assert_eq!(&o["result"], want, "{method} {o}");
            let n = ok_json(
                &modern(Some(ALICE), 4, method, params.clone()).send(addr),
                4,
            );
            let mut got = n["result"].clone();
            // The 2026-07-28 shape adds rmcp's result type and cache hints.
            let obj = got.as_object_mut().unwrap();
            for k in ["resultType", "ttlMs", "cacheScope"] {
                obj.remove(k);
            }
            assert_eq!(&got, want, "{method} {n}");
        }
    }

    // Not ready: the same tools, and a tool call is the not_ready error.
    let a = ok_json(
        &modern(Some(ALICE), 2, "tools/list", json!({})).send(&not_ready),
        2,
    );
    let b = ok_json(
        &modern(Some(ALICE), 2, "tools/list", json!({})).send(&ready),
        2,
    );
    assert_eq!(a, b);
    let c = modern(
        Some(ALICE),
        3,
        "tools/call",
        tool_call("search_code", json!({"query": "x"})),
    )
    .send(&not_ready);
    let c = ok_json(&c, 3);
    assert_eq!(c["result"]["isError"], json!(true), "{c}");
    assert_eq!(
        c["result"]["structuredContent"]["error"]["code"],
        "not_ready"
    );
    let r = modern(None, 3, "tools/list", json!({})).send(&not_ready);
    assert_eq!(r.status, 401);
}

// ------------------------------------------------------------ transcript

/// `s` with each value that differs between two runs of the same build
/// replaced: snapshot tokens (`lfs1.…`) and `perm_as_of`, in plain or in
/// string-escaped JSON.
fn normalise(s: &str) -> String {
    let stop = |c: char| matches!(c, '"' | '\\' | ',' | '}' | ' ' | '\n');
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    loop {
        let tok = rest.find("lfs1.");
        let perm = rest.find("perm_as_of");
        let (at, is_tok) = match (tok, perm) {
            (None, None) => {
                out.push_str(rest);
                return out;
            }
            (Some(t), Some(p)) if p < t => (p, false),
            (Some(t), _) => (t, true),
            (None, Some(p)) => (p, false),
        };
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        if is_tok {
            let end = rest.find(stop).unwrap_or(rest.len());
            out.push_str("lfs1.<token>");
            rest = &rest[end..];
        } else {
            // `perm_as_of`, then the separator (`":`, `\":`, `\":\"`, …),
            // then the value.
            let key = "perm_as_of".len();
            let sep = rest[key..]
                .find(|c: char| !matches!(c, '"' | '\\' | ':' | ' '))
                .map_or(rest.len(), |i| key + i);
            out.push_str(&rest[..sep]);
            rest = &rest[sep..];
            let end = rest.find(stop).unwrap_or(rest.len());
            out.push_str("<perm_as_of>");
            rest = &rest[end..];
        }
    }
}

/// The length in bytes of the JSON array at the start of `s`.
fn json_array_len(s: &str) -> usize {
    let (mut depth, mut in_str, mut esc) = (0usize, false, false);
    for (i, c) in s.char_indices() {
        if in_str {
            match (esc, c) {
                (true, _) => esc = false,
                (false, '\\') => esc = true,
                (false, '"') => in_str = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_str = true,
            '[' | '{' => depth += 1,
            ']' | '}' => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
    }
    panic!("unterminated array: {s}");
}

/// One answer as a client sees it: status, headers other than `Date` and
/// `Content-Length` (sorted, names lower-cased), then the body bytes, all
/// normalised. The tools and the instructions are pinned by their own
/// goldens and are elided here.
fn transcript_entry(label: &str, r: &Resp) -> String {
    let (status, headers, body) = r.observable();
    let mut s = format!("### {label}\n{status}\n");
    for (k, v) in headers {
        if k != "content-length" {
            s.push_str(&format!("{k}: {v}\n"));
        }
    }
    let mut body = String::from_utf8_lossy(&body).into_owned();
    // Elide in place, so the rest of the body keeps its bytes (key order
    // included).
    if let Ok(v) = serde_json::from_str::<Value>(&body) {
        if let Some(i) = v.pointer("/result/instructions") {
            body = body.replace(&i.to_string(), r#""<instructions.txt>""#);
        }
        if v.pointer("/result/tools").is_some() {
            let start = body.find(r#""tools":["#).unwrap() + r#""tools":"#.len();
            let end = start + json_array_len(&body[start..]);
            body.replace_range(start..end, r#""<tools_list.json>""#);
        }
    }
    s.push('\n');
    s.push_str(&normalise(&body));
    s.push_str("\n\n");
    s
}

/// The `/mcp` answers an SDK bump could move without failing any other
/// test, frozen in `tests/golden/mcp_transcript.txt`: the `initialize`
/// result, `server/discover`, notifications and client responses, client
/// capability edge cases, version negotiation, unknown methods, malformed
/// bodies and the transport refusals, on both lifecycles. Written on rmcp
/// 3.12.1. `serverInfo.version` is the crate version, so a release bump
/// changes this file as well. A change needs `LANTERNFISH_BLESS=1` and the
/// reason in the commit (design p5-server §22.1).
#[test]
fn the_mcp_transcript_is_unchanged() {
    let srv = spawn();
    let addr = srv.addr.as_str();
    let mut out = String::new();
    let raw = |label: &str, m: Modern, body: &[u8], out: &mut String| {
        out.push_str(&transcript_entry(label, &m.send_as(addr, addr, body)));
    };
    let sent = |label: &str, m: Modern, out: &mut String| {
        let body = m.msg.to_string();
        raw(label, m, body.as_bytes(), out);
    };
    let info = json!({"name": "transcript", "version": "1"});

    // initialize (legacy): the result bytes and client capability edges.
    for (label, params) in [
        (
            "initialize 2025-06-18",
            json!({"protocolVersion": V2025, "capabilities": {}, "clientInfo": info}),
        ),
        (
            "initialize 2025-03-26",
            json!({"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": info}),
        ),
        (
            "initialize 1900-01-01",
            json!({"protocolVersion": "1900-01-01", "capabilities": {}, "clientInfo": info}),
        ),
        (
            "initialize 2026-07-28",
            json!({"protocolVersion": V2026, "capabilities": {}, "clientInfo": info}),
        ),
        (
            "initialize unknown capabilities",
            json!({"protocolVersion": V2025,
                   "capabilities": {"x-unknown": {"a": 1}, "roots": {"listChanged": true},
                                    "sampling": {}, "elicitation": {}},
                   "clientInfo": info}),
        ),
        (
            "initialize non-object capabilities",
            json!({"protocolVersion": V2025, "capabilities": "x", "clientInfo": info}),
        ),
        (
            "initialize without capabilities",
            json!({"protocolVersion": V2025, "clientInfo": info}),
        ),
    ] {
        sent(
            label,
            legacy(Some(ALICE), 1, "initialize", params),
            &mut out,
        );
    }

    // Notifications and a client response: no answer body.
    let note = |method: &str| json!({"jsonrpc": "2.0", "method": method, "params": {}});
    for (label, m, body) in [
        (
            "legacy notifications/initialized",
            legacy(Some(ALICE), 0, "notifications/initialized", json!({})),
            note("notifications/initialized"),
        ),
        (
            "legacy notifications/cancelled",
            legacy(Some(ALICE), 0, "notifications/cancelled", json!({})),
            json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                   "params": {"requestId": 9, "reason": "x"}}),
        ),
        (
            "legacy unknown notification",
            legacy(Some(ALICE), 0, "notifications/x", json!({})),
            note("notifications/x"),
        ),
        (
            "2026-07-28 notifications/initialized",
            modern(Some(ALICE), 0, "notifications/initialized", json!({})),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized",
                   "params": {"_meta": meta()}}),
        ),
        (
            "client response",
            legacy(Some(ALICE), 0, "ping", json!({})),
            json!({"jsonrpc": "2.0", "id": 7, "result": {}}),
        ),
    ] {
        raw(label, m, body.to_string().as_bytes(), &mut out);
    }

    // server/discover and the other methods, on both lifecycles.
    sent(
        "2026-07-28 server/discover",
        modern(Some(ALICE), 2, "server/discover", json!({})),
        &mut out,
    );
    sent(
        "legacy server/discover",
        legacy(Some(ALICE), 2, "server/discover", json!({})),
        &mut out,
    );
    for (label, caps) in [
        ("unknown", json!({"x-unknown": {"a": 1}, "roots": {}})),
        ("non-object", json!("x")),
    ] {
        let mut m = modern(Some(ALICE), 2, "server/discover", json!({}));
        m.msg["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"] = caps.clone();
        sent(
            &format!("2026-07-28 server/discover, {label} capabilities"),
            m,
            &mut out,
        );
        let mut m = modern(Some(ALICE), 3, "tools/list", json!({}));
        m.msg["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"] = caps;
        sent(
            &format!("2026-07-28 tools/list, {label} capabilities"),
            m,
            &mut out,
        );
    }
    let call = tool_call("list_refs", json!({"repo": "fixtures/alpha"}));
    for (method, params) in [
        ("tools/list", json!({})),
        ("tools/call", call),
        ("ping", json!({})),
        ("foo/bar", json!({})),
    ] {
        sent(
            &format!("2026-07-28 {method}"),
            modern(Some(ALICE), 4, method, params.clone()),
            &mut out,
        );
        sent(
            &format!("legacy {method}"),
            legacy(Some(ALICE), 4, method, params),
            &mut out,
        );
    }

    // Version negotiation on the 2026-07-28 path.
    let versioned = |header: Option<&str>, in_meta: Option<&str>| {
        let mut m = modern(Some(ALICE), 5, "tools/list", json!({}));
        m = match header {
            Some(h) => m.with("MCP-Protocol-Version", h),
            None => m.without("MCP-Protocol-Version"),
        };
        let meta = m.msg["params"]["_meta"].as_object_mut().unwrap();
        match in_meta {
            Some(v) => meta.insert("io.modelcontextprotocol/protocolVersion".into(), json!(v)),
            None => meta.remove("io.modelcontextprotocol/protocolVersion"),
        };
        m
    };
    for (header, in_meta) in [
        (Some("1900-01-01"), Some("1900-01-01")),
        (Some("1900-01-01"), None),
        (Some(V2026), Some("1900-01-01")),
        (Some("1900-01-01"), Some(V2026)),
        (Some(V2025), Some(V2026)),
        (Some("2099-01-01"), Some("2099-01-01")),
        (None, Some(V2026)),
    ] {
        sent(
            &format!("version header {header:?}, _meta {in_meta:?}"),
            versioned(header, in_meta),
            &mut out,
        );
    }
    sent(
        "legacy, version header 1900-01-01",
        legacy(Some(ALICE), 5, "tools/list", json!({})).with("MCP-Protocol-Version", "1900-01-01"),
        &mut out,
    );

    // Malformed bodies, on both lifecycles' headers.
    for body in [
        &b""[..],
        b"{",
        br#"{"jsonrpc":"2.0","id":6}"#,
        br#"{"jsonrpc":"1.0","id":6,"method":"tools/list"}"#,
    ] {
        let b = String::from_utf8_lossy(body);
        raw(
            &format!("legacy body {b}"),
            legacy(Some(ALICE), 6, "tools/list", json!({})),
            body,
            &mut out,
        );
        raw(
            &format!("2026-07-28 body {b}"),
            modern(Some(ALICE), 6, "tools/list", json!({})),
            body,
            &mut out,
        );
    }

    // Transport refusals.
    sent(
        "wrong Content-Type",
        legacy(Some(ALICE), 7, "tools/list", json!({})).with("Content-Type", "text/plain"),
        &mut out,
    );
    sent(
        "Accept without text/event-stream",
        legacy(Some(ALICE), 7, "tools/list", json!({})).with("Accept", "application/json"),
        &mut out,
    );
    sent(
        "no token",
        legacy(None, 7, "tools/list", json!({})),
        &mut out,
    );
    let auth = format!("Bearer {ALICE}");
    for method in ["GET", "DELETE"] {
        let r = request(
            addr,
            addr,
            method,
            "/mcp",
            &[
                ("Authorization", &auth),
                ("Accept", "application/json, text/event-stream"),
            ],
            b"",
        );
        out.push_str(&transcript_entry(&format!("{method} /mcp"), &r));
    }

    golden::check_golden("mcp_transcript.txt", &out);
}

/// The lean arm over `/mcp` (`--arm lean`, without and with `--nav`), in
/// `tests/golden/mcp_transcript_lean.txt` and `mcp_transcript_lean_nav.txt`:
/// `initialize`, `tools/list`, a call of a tool the arm lists and calls of
/// tools it does not, on both lifecycles. The tools and the instructions
/// are elided as in [`the_mcp_transcript_is_unchanged`] and compared here
/// with the arm's own goldens (`lean_arm.rs`). The fixtures index has no
/// nav files, so with `--nav` the finders are listed and answer at the
/// search tier.
#[test]
fn the_lean_mcp_transcript_is_unchanged() {
    for (more, suffix) in [
        (&["--arm", "lean"][..], "lean"),
        (&["--arm", "lean", "--nav"][..], "lean_nav"),
    ] {
        let srv = spawn_with(more);
        let addr = srv.addr.as_str();
        let mut out = String::new();
        let mut sent = |label: &str, m: Modern| {
            let body = m.msg.to_string();
            out.push_str(&transcript_entry(
                label,
                &m.send_as(addr, addr, body.as_bytes()),
            ));
        };
        sent(
            "initialize 2025-06-18",
            legacy(
                Some(ALICE),
                1,
                "initialize",
                json!({"protocolVersion": V2025, "capabilities": {},
                       "clientInfo": {"name": "transcript", "version": "1"}}),
            ),
        );
        sent(
            "2026-07-28 server/discover",
            modern(Some(ALICE), 2, "server/discover", json!({})),
        );
        for (tool, args) in [
            ("list_refs", json!({"repo": "fixtures/alpha"})),
            ("lf_nav_definitions", json!({"symbol": "healthHandler"})),
            ("explain_query", json!({"query": "healthHandler"})),
            ("list_tree", json!({"repo": "fixtures/alpha"})),
            (
                "lf_nav_outline",
                json!({"repo": "fixtures/alpha", "path": "src/main.go"}),
            ),
        ] {
            let call = tool_call(tool, args);
            sent(
                &format!("2026-07-28 tools/call {tool}"),
                modern(Some(ALICE), 4, "tools/call", call.clone()),
            );
            sent(
                &format!("legacy tools/call {tool}"),
                legacy(Some(ALICE), 4, "tools/call", call),
            );
        }
        sent(
            "2026-07-28 tools/list",
            modern(Some(ALICE), 3, "tools/list", json!({})),
        );
        sent(
            "legacy tools/list",
            legacy(Some(ALICE), 3, "tools/list", json!({})),
        );
        let out = out
            .replace(
                "<instructions.txt>",
                &format!("<instructions_{suffix}.txt>"),
            )
            .replace("<tools_list.json>", &format!("<tools_list_{suffix}.json>"));
        golden::check_golden(&format!("mcp_transcript_{suffix}.txt"), &out);

        // What the transcript elides is the arm's own goldens.
        let l = ok_json(
            &modern(Some(ALICE), 2, "tools/list", json!({})).send(addr),
            2,
        );
        golden::check_golden(
            &format!("tools_list_{suffix}.json"),
            &golden::tools_text(&l["result"]["tools"]),
        );
        let init = ok_json(
            &legacy(
                Some(ALICE),
                3,
                "initialize",
                json!({"protocolVersion": V2025, "capabilities": {},
                       "clientInfo": {"name": "lifecycle-test", "version": "1"}}),
            )
            .send(addr),
            3,
        );
        golden::check_golden(
            &format!("instructions_{suffix}.txt"),
            init["result"]["instructions"].as_str().unwrap(),
        );
    }
}
