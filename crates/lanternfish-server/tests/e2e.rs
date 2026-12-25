//! End to end: spawn the `lanternfish-server` binary on the fixtures index
//! (127.0.0.1, ephemeral port) and call every tool over HTTP/JSON and over
//! MCP Streamable HTTP, with a tiny std HTTP/1.1 client (no network beyond
//! localhost).
//!
//! Checks: `/healthz`; the uniform 401; no RFC 9728 metadata (static
//! tokens); the Origin check; every tool on
//! both transports, with HTTP envelopes byte-identical to MCP
//! `structuredContent` (same principal and view generation reuse the same
//! lease); `tools/list` (8 tools, `readOnlyHint`, schemas); the stubs'
//! 501 / `isError`; a foreign snapshot token; and bob's view through the
//! binary (no invisible ref or repo shows).

#[path = "support/golden.rs"]
mod golden;
#[path = "support/whole.rs"]
mod whole;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use lanternfish_core::fixtures;
use lanternfish_core::{Engine, Manifest};
use lanternfish_index::SpikeEngine;
use lanternfish_server::principal::token_hash_hex;
use serde_json::{Value, json};

const ALICE: &str = "tok-alice-0123456789";
const BOB: &str = "tok-bob-0123456789";

struct Server {
    child: Child,
    addr: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn(dir: &Path, m_path: &Path, idx: &Path) -> Server {
    spawn_with_stderr(dir, m_path, idx, Stdio::null())
}

fn spawn_with_stderr(dir: &Path, m_path: &Path, idx: &Path, stderr: Stdio) -> Server {
    let tokens = dir.join("tokens.json");
    let t = json!({"tokens": [
        {"blake3": token_hash_hex(ALICE), "principal": {"id": "alice", "display": "alice@example.test"}},
        {"blake3": token_hash_hex(BOB), "principal": {"id": "bob", "display": "bob@example.test"}},
    ]});
    std::fs::write(&tokens, t.to_string()).unwrap();
    std::fs::set_permissions(&tokens, std::fs::Permissions::from_mode(0o600)).unwrap();
    let vis = dir.join("visibility.json");
    let v = json!({"principals": {
        "alice": ["fixtures/*"],
        "bob": ["fixtures/*", "!fixtures/alpha-fork", "!fixtures/alpha@refs/heads/feature-x"],
    }});
    std::fs::write(&vis, v.to_string()).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_lanternfish-server"))
        .args(["serve", "--listen", "127.0.0.1:0"])
        .arg("--manifest")
        .arg(m_path)
        .arg("--index")
        .arg(idx)
        .arg("--tokens")
        .arg(&tokens)
        .arg("--visibility")
        .arg(&vis)
        .args(["--allowed-origin", "http://localhost:3000"])
        .stdout(Stdio::piped())
        .stderr(stderr)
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
    Server { child, addr }
}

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
}

fn request(addr: &str, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Resp {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    // One write: a server that refuses by the head alone may close before a
    // second one arrives, and that resets the connection. One that refuses early
    // (413) may close before all is written: what arrived counts if it is whole.
    let wrote = s.write_all(&[req.as_bytes(), body].concat());
    let (head, body) = whole::read(&mut s, method)
        .unwrap_or_else(|e| panic!("{method} {path}: {e} (write: {wrote:?})"));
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
    Resp {
        status,
        headers,
        body,
    }
}

fn http_tool(addr: &str, tok: &str, tool: &str, args: &Value) -> Resp {
    let auth = format!("Bearer {tok}");
    request(
        addr,
        "POST",
        &format!("/v1/tools/{tool}"),
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        args.to_string().as_bytes(),
    )
}

fn mcp(addr: &str, tok: Option<&str>, msg: &Value) -> Resp {
    let auth = tok.map(|t| format!("Bearer {t}"));
    let mut h = vec![
        ("Content-Type", "application/json"),
        ("Accept", "application/json, text/event-stream"),
    ];
    if msg["method"] != "initialize" {
        h.push(("MCP-Protocol-Version", "2025-06-18"));
    }
    if let Some(a) = &auth {
        h.push(("Authorization", a));
    }
    request(addr, "POST", "/mcp", &h, msg.to_string().as_bytes())
}

fn mcp_call(addr: &str, tok: &str, id: u64, tool: &str, args: &Value) -> Value {
    let r = mcp(
        addr,
        Some(tok),
        &json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": tool, "arguments": args}}),
    );
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    let v = r.json();
    assert_eq!(v["id"], json!(id), "{v}");
    v["result"].clone()
}

/// An answer counts only as a whole, also after a reset.
#[test]
fn an_answer_that_is_cut_short_is_none() {
    struct Cut<'a>(&'a [u8], Option<std::io::ErrorKind>);
    impl Read for Cut<'_> {
        fn read(&mut self, to: &mut [u8]) -> std::io::Result<usize> {
            match (self.0.read(to)?, self.1) {
                (0, Some(e)) => Err(e.into()),
                (n, _) => Ok(n),
            }
        }
    }
    use std::io::ErrorKind::{ConnectionReset, WouldBlock};
    let (len, chunks) = ("Content-Length: 4", "Transfer-Encoding: chunked");
    for (method, status, field, body, whole, whole_if_reset) in [
        ("POST", 413, len, "four", Some("four"), true),
        ("POST", 413, len, "fou", None, false),
        ("POST", 413, len, "", None, false),
        ("POST", 413, len, "fours", None, false),
        (
            "GET",
            200,
            chunks,
            "4\r\nfour\r\n0\r\n\r\n",
            Some("four"),
            true,
        ),
        ("GET", 200, chunks, "4\r\nfour\r\n0\r\n", None, false),
        ("GET", 200, chunks, "4\r\nfour\r\n", None, false),
        ("GET", 200, chunks, "4\r\nfo", None, false),
        ("GET", 200, chunks, "", None, false),
        // Nothing says how long it is but the end.
        ("GET", 200, "X: y", "four", Some("four"), false),
        ("HEAD", 200, len, "", Some(""), true),
        ("GET", 304, len, "", Some(""), true),
        ("DELETE", 204, "X: y", "", Some(""), true),
    ] {
        let raw = format!("HTTP/1.1 {status} S\r\n{field}\r\n\r\n{body}");
        let of = |end| {
            let got = whole::read(&mut Cut(raw.as_bytes(), end), method);
            got.ok().map(|(_, body)| String::from_utf8(body).unwrap())
        };
        assert_eq!(of(None).as_deref(), whole, "{raw:?}");
        let reset = whole.filter(|_| whole_if_reset);
        assert_eq!(of(Some(ConnectionReset)).as_deref(), reset, "{raw:?}");
        assert_eq!(of(Some(WouldBlock)), None, "{raw:?}");
    }
    let head = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n";
    assert!(whole::read(&mut Cut(head, Some(ConnectionReset)), "GET").is_err());
}

#[test]
#[should_panic(expected = "4 of 10 bytes of the body")]
fn a_request_fails_when_the_answer_is_short() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let _ = s.read(&mut [0; 4096]);
        s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nfour")
            .unwrap();
    });
    request(&addr, "GET", "/", &[], b"");
}

#[test]
fn every_tool_over_http_and_mcp() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let fx = dir.path().join("fixtures");
    let m: Manifest = fixtures::build(&fx).unwrap();
    let idx = dir.path().join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
    let srv = spawn(dir.path(), &fx.join("fixtures.manifest.json"), &idx);
    let addr = srv.addr.as_str();
    let feature_x_tip = m
        .repo("fixtures/alpha")
        .unwrap()
        .refs
        .iter()
        .find(|r| r.name == "refs/heads/feature-x")
        .unwrap()
        .commit
        .clone();

    // /healthz: open, says nothing else.
    let h = request(addr, "GET", "/healthz", &[], b"");
    assert_eq!((h.status, h.body.as_slice()), (200, &b"ok"[..]));

    // The uniform 401, on both transports.
    let args = json!({"query": "healthHandler"});
    let mut seen = Vec::new();
    for hdr in [
        None,
        Some("Bearer nope"),
        Some("Basic YWxpY2U6eA=="),
        Some("Bearer"),
        Some("Bearer  two spaces"),
    ] {
        for path in ["/v1/tools/search_code", "/mcp"] {
            let mut hs = vec![("Content-Type", "application/json")];
            if let Some(v) = hdr {
                hs.push(("Authorization", v));
            }
            let r = request(addr, "POST", path, &hs, args.to_string().as_bytes());
            assert_eq!(r.status, 401, "{hdr:?} {path}");
            assert_eq!(r.header("www-authenticate"), Some("Bearer"));
            seen.push(r.body);
        }
    }
    assert!(seen.windows(2).all(|w| w[0] == w[1]), "401 bodies differ");

    // The dev binary has static tokens only, so no authorization server
    // to advertise: the RFC 9728 paths answer exactly as an unknown path.
    let alice = format!("Bearer {ALICE}");
    for hdr in [None, Some("Bearer nope"), Some(alice.as_str())] {
        let hs: Vec<(&str, &str)> = hdr.map(|v| ("Authorization", v)).into_iter().collect();
        let unknown = request(addr, "GET", "/no-such-path-7f3a", &hs, b"");
        for path in [
            "/.well-known/oauth-protected-resource",
            "/.well-known/oauth-protected-resource/mcp",
        ] {
            let r = request(addr, "GET", path, &hs, b"");
            assert_eq!(
                (r.status, r.header("www-authenticate"), &r.body),
                (
                    unknown.status,
                    unknown.header("www-authenticate"),
                    &unknown.body
                ),
                "{path} {hdr:?}"
            );
        }
    }

    // Origin allowlist (DNS rebinding): refused before auth matters.
    for path in ["/v1/tools/search_code", "/mcp"] {
        let auth = format!("Bearer {ALICE}");
        let r = request(
            addr,
            "POST",
            path,
            &[("Authorization", &auth), ("Origin", "http://evil.example")],
            args.to_string().as_bytes(),
        );
        assert_eq!(r.status, 403, "{path}");
    }
    let ok_origin = request(
        addr,
        "POST",
        "/v1/tools/search_code",
        &[
            ("Authorization", &format!("Bearer {ALICE}")),
            ("Origin", "http://localhost:3000"),
        ],
        args.to_string().as_bytes(),
    );
    assert_eq!(ok_origin.status, 200);

    // MCP initialize and tools/list.
    let init = mcp(
        addr,
        Some(ALICE),
        &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "e2e", "version": "0"}}}),
    );
    assert_eq!(init.status, 200, "{}", String::from_utf8_lossy(&init.body));
    let init = init.json();
    let res = &init["result"];
    assert_eq!(res["protocolVersion"], "2025-06-18");
    assert!(res["capabilities"]["tools"].is_object());
    assert!(
        res["instructions"]
            .as_str()
            .unwrap()
            .contains("search_code")
    );
    assert_eq!(res["serverInfo"]["name"], "lanternfish");
    let notif = mcp(
        addr,
        Some(ALICE),
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    );
    assert!(
        notif.status == 202 || notif.status == 200,
        "{}",
        notif.status
    );
    let list = mcp(
        addr,
        Some(ALICE),
        &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    );
    assert_eq!(list.status, 200);
    let tools = list.json()["result"]["tools"].as_array().unwrap().clone();
    // The frozen toolset and instructions, byte for byte (design §17.7).
    golden::check_golden(
        "tools_list.json",
        &golden::tools_text(&list.json()["result"]["tools"]),
    );
    golden::check_golden(
        "instructions.txt",
        init["result"]["instructions"].as_str().unwrap(),
    );
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, lanternfish_server::tools::TOOL_NAMES);
    let frozen: Vec<Value> = lanternfish_server::tools::definitions();
    for (t, d) in tools.iter().zip(&frozen) {
        assert_eq!(
            t["annotations"]["readOnlyHint"],
            json!(true),
            "{}",
            t["name"]
        );
        assert_eq!(t["inputSchema"], d["inputSchema"], "{}", t["name"]);
        assert_eq!(t["description"], d["description"]);
    }

    // Every tool on both transports; HTTP envelope == MCP structuredContent.
    let calls = [
        (
            "search_code",
            json!({"query": "healthHandler", "refs": ["refs/**"]}),
        ),
        (
            "search_code",
            json!({"query": "func", "mode": "files", "k": 2}),
        ),
        (
            "search_code",
            json!({"query": "TODO", "mode": "repo_counts", "refs": ["refs/**"]}),
        ),
        (
            "search_code",
            json!({"query": "case:yes Handler -test", "syntax": "zoekt", "response_format": "detailed"}),
        ),
        ("glob", json!({"pattern": "**/*.go", "refs": ["refs/**"]})),
        ("list_tree", json!({"repo": "fixtures/edge", "depth": 2})),
        (
            "read_file",
            json!({"repo": "fixtures/alpha", "path": "src/main.go", "limit": 5}),
        ),
        ("list_refs", json!({"repo": "fixtures/alpha"})),
        (
            "list_refs",
            json!({"repo": "fixtures/alpha", "contains_commit": feature_x_tip}),
        ),
        ("explain_query", json!({"query": "healthHandler"})),
    ];
    for (i, (tool, a)) in calls.iter().enumerate() {
        let h = http_tool(addr, ALICE, tool, a);
        assert_eq!(
            h.status,
            200,
            "{tool} {a}: {}",
            String::from_utf8_lossy(&h.body)
        );
        let env = h.json();
        for k in [
            "complete",
            "generation",
            "snapshot",
            "perm_as_of",
            "skipped",
            "results",
        ] {
            assert!(env.get(k).is_some(), "{tool}: no {k}");
        }
        let r = mcp_call(addr, ALICE, 10 + i as u64, tool, a);
        assert_eq!(r["isError"], json!(false), "{tool}: {r}");
        // A cursor is a fresh token per call (search_code's, in the
        // envelope): both transports carry one or neither.
        let (mut sc, mut env) = (r["structuredContent"].clone(), env);
        let (ca, cb) = (
            sc.as_object_mut().and_then(|o| o.remove("cursor")),
            env.as_object_mut().and_then(|o| o.remove("cursor")),
        );
        assert_eq!(ca.is_some(), cb.is_some(), "{tool}: one transport paged");
        assert_eq!(sc, env, "{tool}: transports differ");
        let text = r["content"][0]["text"].as_str().unwrap();
        if a.get("response_format").is_some() {
            // detailed: the whole envelope as JSON.
            let mut parsed: Value = serde_json::from_str(text).unwrap();
            if let Some(o) = parsed.as_object_mut() {
                o.remove("cursor");
            }
            assert_eq!(parsed, env);
        } else {
            assert!(text.contains("snapshot: lfs1."), "{tool}: {text}");
        }
    }
    let contains = http_tool(
        addr,
        ALICE,
        "list_refs",
        &json!({"repo": "fixtures/alpha", "contains_commit": feature_x_tip}),
    )
    .json();
    assert_eq!(
        contains["results"]["refs"],
        json!([{"name": "refs/heads/feature-x", "kind": "branch", "commit": feature_x_tip,
                 "is_default": false, "indexed": true}])
    );
    let read = mcp_call(
        addr,
        ALICE,
        30,
        "read_file",
        &json!({"repo": "fixtures/alpha", "path": "src/main.go", "limit": 2}),
    );
    let text = read["content"][0]["text"].as_str().unwrap();
    assert!(
        text.starts_with("fixtures/alpha@refs/heads/main:src/main.go lines 1-2 of "),
        "{text}"
    );
    assert!(text.contains("next_offset: 3"));

    // compare_revisions: a page over HTTP, the next one over MCP with its
    // cursor (one principal, one lease table), and unknown_commit as 400 /
    // isError.
    {
        let a = json!({"repo": "fixtures/alpha", "base": "v0.9", "head": "feature-x", "k": 1});
        let h = http_tool(addr, ALICE, "compare_revisions", &a);
        assert_eq!(h.status, 200);
        let e = h.json();
        assert_eq!(e["results"]["changes"].as_array().unwrap().len(), 1);
        assert_eq!(e["truncation_reason"]["kind"], "k_limit");
        let cur = e["results"]["cursor"].as_str().unwrap();
        let mut b = a.clone();
        b["cursor"] = json!(cur);
        let r = mcp_call(addr, ALICE, 40, "compare_revisions", &b);
        assert_eq!(r["isError"], json!(false));
        let sc = &r["structuredContent"];
        assert_eq!(sc["snapshot"], e["snapshot"]);
        assert_ne!(
            sc["results"]["changes"][0]["path"],
            e["results"]["changes"][0]["path"]
        );
        let text = r["content"][0]["text"].as_str().unwrap();
        assert!(
            text.starts_with("fixtures/alpha: refs/tags/v0.9 ("),
            "{text}"
        );
        let bad = json!({"repo": "fixtures/alpha", "base": "0123456789abcdef0123456789abcdef01234567", "head": "main"});
        let h = http_tool(addr, ALICE, "compare_revisions", &bad);
        assert_eq!(h.status, 400);
        let e = h.json();
        assert_eq!(e["error"]["code"], "unknown_commit");
        let r = mcp_call(addr, ALICE, 42, "compare_revisions", &bad);
        assert_eq!(r["isError"], json!(true));
        assert_eq!(r["structuredContent"], e);
    }

    // where_else: the same envelope over both transports.
    let a = json!({"target": {"file": {"repo": "fixtures/alpha", "path": "src/main.go"}}});
    let h = http_tool(addr, ALICE, "where_else", &a);
    assert_eq!(h.status, 200);
    let e = h.json();
    assert!(
        e["results"]["occurrence_count"].as_u64().unwrap() >= 1,
        "{e}"
    );
    let r = mcp_call(addr, ALICE, 41, "where_else", &a);
    assert_eq!(r["isError"], json!(false));
    let mut sc = r["structuredContent"].clone();
    let mut eh = e.clone();
    sc["snapshot"] = json!("T");
    eh["snapshot"] = json!("T");
    assert_eq!(sc, eh);
    let text = r["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("fixtures/alpha@refs/heads/main:src/main.go exact"),
        "{text}"
    );

    // Transport errors.
    assert_eq!(http_tool(addr, ALICE, "rm_rf", &json!({})).status, 404);
    let bad = request(
        addr,
        "POST",
        "/v1/tools/search_code",
        &[("Authorization", &format!("Bearer {ALICE}"))],
        b"[1, 2]",
    );
    assert_eq!(bad.status, 400);
    assert_eq!(bad.json()["error"]["code"], "invalid_argument");
    let big = format!("{{\"query\": \"{}\"}}", "x".repeat(70 << 10));
    let big = request(
        addr,
        "POST",
        "/v1/tools/search_code",
        &[("Authorization", &format!("Bearer {ALICE}"))],
        big.as_bytes(),
    );
    assert_eq!(big.status, 413);
    let unknown_field = http_tool(
        addr,
        ALICE,
        "read_file",
        &json!({"repo": "fixtures/alpha", "path": "README.md", "principal": "bob"}),
    );
    assert_eq!(unknown_field.status, 400);
    // An unknown tool: HTTP 404 `unknown_tool`, MCP JSON-RPC -32602.
    let nope = http_tool(addr, ALICE, "no_such_tool", &json!({}));
    assert_eq!(nope.status, 404);
    assert_eq!(nope.json()["error"]["code"], "unknown_tool");
    let r = mcp(
        addr,
        Some(ALICE),
        &json!({"jsonrpc": "2.0", "id": 77, "method": "tools/call",
                "params": {"name": "no_such_tool", "arguments": {}}}),
    );
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    let v = r.json();
    assert_eq!(v["id"], json!(77), "{v}");
    assert!(v.get("result").is_none(), "{v}");
    assert_eq!(v["error"]["code"], json!(-32602), "{v}");
    let get = request(
        addr,
        "GET",
        "/mcp",
        &[
            ("Authorization", &format!("Bearer {ALICE}")),
            ("Accept", "text/event-stream"),
        ],
        b"",
    );
    assert_eq!(get.status, 405, "stateless MCP has no GET stream");

    // Bob through the binary: alice's token is garbage to him, and no
    // invisible ref or repo shows.
    let alice_tok = http_tool(addr, ALICE, "list_refs", &json!({"repo": "fixtures/alpha"})).json()
        ["snapshot"]
        .as_str()
        .unwrap()
        .to_string();
    let stolen = http_tool(
        addr,
        BOB,
        "list_refs",
        &json!({"repo": "fixtures/alpha", "snapshot": alice_tok}),
    );
    let garbage = http_tool(
        addr,
        BOB,
        "list_refs",
        &json!({"repo": "fixtures/alpha", "snapshot": "lfs1.AAAAAAAAAAAAAAAAAAAAAA"}),
    );
    assert_eq!(stolen.status, 409);
    assert_eq!(stolen.body, garbage.body);
    let refs = mcp_call(
        addr,
        BOB,
        50,
        "list_refs",
        &json!({"repo": "fixtures/alpha"}),
    );
    let names: Vec<&str> = refs["structuredContent"]["results"]["refs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    assert!(!names.contains(&"refs/heads/feature-x"), "{names:?}");
    let hidden = mcp_call(
        addr,
        BOB,
        51,
        "read_file",
        &json!({"repo": "fixtures/alpha", "ref": "feature-x", "path": "src/feature_x.go"}),
    );
    let nonexistent = mcp_call(
        addr,
        BOB,
        51,
        "read_file",
        &json!({"repo": "fixtures/alpha", "ref": "no-such-branch", "path": "src/feature_x.go"}),
    );
    assert_eq!(hidden["isError"], json!(true));
    assert_eq!(hidden["structuredContent"]["error"]["code"], "unknown_ref");
    // Same code and hint (visible refs only); the detail echoes the
    // caller's own string.
    assert_eq!(
        hidden["structuredContent"]["error"]["hint"],
        nonexistent["structuredContent"]["error"]["hint"]
    );
    let fork = mcp_call(
        addr,
        BOB,
        52,
        "list_tree",
        &json!({"repo": "fixtures/alpha-fork"}),
    );
    let none = mcp_call(
        addr,
        BOB,
        52,
        "list_tree",
        &json!({"repo": "fixtures/no-such"}),
    );
    assert_eq!(fork["structuredContent"]["error"]["code"], "unknown_repo");
    assert_eq!(
        fork["structuredContent"]["error"]["hint"],
        none["structuredContent"]["error"]["hint"]
    );
    let search = mcp_call(
        addr,
        BOB,
        53,
        "search_code",
        &json!({"query": "retries", "refs": ["refs/**"], "k": null}),
    );
    let text = search["content"][0]["text"].as_str().unwrap();
    assert!(!text.contains("alpha-fork"), "{text}");
    drop(srv);
}

/// Review M4 (lane index-robust D1): a document whose content fails its
/// checksum (bytes flipped in `content.bin` under a running server) fails
/// every query that reads it, over HTTP and over MCP, with the generic
/// `internal` error: never an answer, complete or not, without it. The
/// operator log names the blob and the remedy, once (rate limited), and
/// never a repo, path or query. A query that does not read it answers.
#[test]
fn a_corrupt_document_fails_the_query_over_http_and_mcp() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let fx = dir.path().join("fixtures");
    let m: Manifest = fixtures::build(&fx).unwrap();
    let idx = dir.path().join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
    // Every document holding `healthHandler`: flip one bit of each
    // occurrence (the postings still name these docs as candidates).
    let content = idx.join("content.bin");
    let mut bytes = std::fs::read(&content).unwrap();
    let needle = b"healthHandler";
    let mut flipped = 0;
    let mut at = 0;
    while let Some(p) = bytes[at..].windows(needle.len()).position(|w| w == needle) {
        bytes[at + p + 1] ^= 0x20;
        flipped += 1;
        at += p + needle.len();
    }
    assert!(flipped > 0);
    std::fs::write(&content, bytes).unwrap();
    let log = dir.path().join("stderr.log");
    let srv = spawn_with_stderr(
        dir.path(),
        &fx.join("fixtures.manifest.json"),
        &idx,
        Stdio::from(std::fs::File::create(&log).unwrap()),
    );
    let addr = srv.addr.as_str();
    let corrupt = [
        ("search_code", json!({"query": "healthHandler"})),
        (
            "read_file",
            json!({"repo": "fixtures/alpha", "path": "src/main.go"}),
        ),
    ];
    for (i, (tool, a)) in corrupt.iter().enumerate() {
        let h = http_tool(addr, ALICE, tool, a);
        assert_eq!(
            h.status,
            500,
            "{tool}: {}",
            String::from_utf8_lossy(&h.body)
        );
        let e = h.json();
        assert_eq!(e["error"]["code"], "internal", "{tool}: {e}");
        assert!(
            e.get("results").is_none() && e.get("complete").is_none(),
            "{e}"
        );
        let r = mcp_call(addr, ALICE, 900 + i as u64, tool, a);
        assert_eq!(r["isError"], json!(true), "{tool}: {r}");
        assert!(r["structuredContent"].get("results").is_none(), "{r}");
    }
    // Unaffected: a query whose candidates do not include those docs.
    let h = http_tool(addr, ALICE, "list_refs", &json!({"repo": "fixtures/alpha"}));
    assert_eq!(h.status, 200);
    drop(srv);
    let text = std::fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("does not match its checksum"))
        .collect();
    assert_eq!(lines.len(), 1, "logged once, rate limited: {text}");
    let l = lines[0];
    assert!(
        l.contains("blob sha1:") && l.contains("lanternfish compact"),
        "{l}"
    );
    for secret in ["fixtures/alpha", "main.go", "healthHandler"] {
        assert!(!l.contains(secret), "the log line names {secret}: {l}");
    }
}
