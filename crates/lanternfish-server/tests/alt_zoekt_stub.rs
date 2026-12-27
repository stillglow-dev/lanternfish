//! The Zoekt backend against a stub webserver (axum on `127.0.0.1:0`)
//! with canned replies (design alt-backends §11.1, §11.7, §11.9). Runs
//! without Zoekt installed.
//!
//! - Reply conversion: branches expanded, refs outside the scope dropped,
//!   filters applied locally, `\r` kept, placeholders dropped and disclosed.
//! - Honest completeness: `FilesSkipped` → `backend_error`, cancellation
//!   counters, a 500 past the deadline and the reply cap → `budget`; a 400
//!   → `invalid_query`; other errors → `internal`.
//! - Pins: drift refuses startup and, on the recheck, every later call; a
//!   missing branch is `ref_not_indexed`.
//! - The binary: `tools/list` and `initialize` equal the `--arm search`
//!   golden files (I1); `/api/search` is not served; every CLI refusal.

#[path = "support/alt.rs"]
mod alt;
#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/fixture_dir.rs"]
mod dirs;
use dirs::fixture_dir;
#[path = "support/golden.rs"]
mod golden;

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use alt::{alt_core, call, fixture};
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use lanternfish_server::alt::AltBackend;
use lanternfish_server::alt::zoekt::ZoektBackend;
use lanternfish_server::principal::token_hash_hex;
use serde_json::{Value, json};

// ------------------------------------------------------------------ stub

#[derive(Default)]
struct Stub {
    list: Value,
    placeholders: Value,
    replies: VecDeque<(u16, String)>,
    queries: Vec<String>,
    /// Every `/api/search` body but the placeholder scan's.
    bodies: Vec<Value>,
}

type St = Arc<Mutex<Stub>>;

async fn list(State(st): State<St>) -> (StatusCode, String) {
    (StatusCode::OK, st.lock().unwrap().list.to_string())
}

async fn search(State(st): State<St>, body: String) -> (StatusCode, String) {
    let v: Value = serde_json::from_str(&body).unwrap();
    let q = v["Q"].as_str().unwrap_or_default().to_string();
    let mut s = st.lock().unwrap();
    if q.contains("NOT-INDEXED") {
        return (StatusCode::OK, s.placeholders.to_string());
    }
    s.queries.push(q);
    s.bodies.push(v);
    let (code, body) = s
        .replies
        .pop_front()
        .unwrap_or_else(|| (200, result(vec![], json!({})).to_string()));
    (StatusCode::from_u16(code).unwrap(), body)
}

fn b64(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                out.push(T[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn file(repo: &str, branches: &[&str], path: &str, lines: &[(u64, &str)]) -> Value {
    json!({
        "FileName": path,
        "Repository": repo,
        "Branches": branches,
        "LineMatches": lines.iter().map(|(n, t)| json!({
            "Line": b64(t.as_bytes()), "LineNumber": n, "FileName": false
        })).collect::<Vec<_>>(),
    })
}

/// A `/api/search` reply with `files` and extra `Result` fields.
fn result(files: Vec<Value>, extra: Value) -> Value {
    let mut r = json!({"Files": files, "FileCount": files.len()});
    for (k, v) in extra.as_object().unwrap() {
        r[k] = v.clone();
    }
    json!({"Result": r})
}

/// `/api/list` for every catalog ref at its pin, less `drop` and with
/// `bump` at another commit.
fn list_of(drop: &[(&str, &str)], bump: &[(&str, &str)]) -> Value {
    let snap = &fixture().snap;
    let mut repos = Vec::new();
    for r in snap.repos() {
        let branches: Vec<Value> = r
            .refs
            .iter()
            .map(|&id| &snap.refs()[id as usize])
            .filter(|rf| !drop.contains(&(r.id.as_str(), rf.name.as_str())))
            .map(|rf| {
                let v = if bump.contains(&(r.id.as_str(), rf.name.as_str())) {
                    "0".repeat(40)
                } else {
                    rf.commit.clone()
                };
                json!({"Name": rf.name, "Version": v})
            })
            .collect();
        repos.push(json!({"Repository": {"Name": r.id, "Branches": branches}}));
    }
    json!({"List": {"Repos": repos}})
}

const PLACEHOLDER: &str = "NOT-INDEXED: contains binary content";

fn default_placeholders() -> Value {
    result(
        vec![
            file(
                "fixtures/edge",
                &["refs/heads/main"],
                "late_nul.txt",
                &[(1, PLACEHOLDER)],
            ),
            file(
                "fixtures/edge",
                &["refs/heads/main"],
                "binary.bin",
                &[(1, PLACEHOLDER)],
            ),
        ],
        json!({}),
    )
}

/// Start a stub; returns its URL and state.
fn stub() -> (String, St) {
    let st: St = Arc::new(Mutex::new(Stub {
        list: list_of(&[], &[]),
        placeholders: default_placeholders(),
        ..Default::default()
    }));
    let (tx, rx) = std::sync::mpsc::channel();
    let s2 = st.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            tx.send(l.local_addr().unwrap()).unwrap();
            let app = Router::new()
                .route("/api/list", post(list))
                .route("/api/search", post(search))
                .with_state(s2);
            axum::serve(l, app).await.unwrap();
        });
    });
    let addr = rx.recv().unwrap();
    (format!("http://{addr}"), st)
}

fn connect(url: &str) -> ZoektBackend {
    ZoektBackend::connect(url, fixture().snap.as_ref()).unwrap()
}

fn core_of(z: ZoektBackend) -> lanternfish_server::core::Core {
    alt_core(&fixture().snap, AltBackend::new(Arc::new(z))).0
}

fn push(st: &St, code: u16, body: Value) {
    st.lock()
        .unwrap()
        .replies
        .push_back((code, body.to_string()));
}

fn skipped(v: &Value) -> Vec<(String, String, String)> {
    v["ok"]["skipped"]
        .as_array()
        .unwrap_or_else(|| panic!("{v}"))
        .iter()
        .map(|e| {
            (
                e["reason"].as_str().unwrap().to_string(),
                e["scope"]["repo"].as_str().unwrap_or_default().to_string(),
                e["scope"]["ref"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect()
}

// ------------------------------------------------------------------ tests

#[test]
fn matches_cursor_is_refused_before_querying_the_backend() {
    use lanternfish_server::{admission::CancelToken, principal::Principal, tools};

    let (url, st) = stub();
    let c = core_of(connect(&url));
    let principal = Principal::user("alice");
    let ui_search = |args: &Value| {
        tools::call_as(
            &c,
            &principal,
            "search_code",
            args,
            CancelToken::new(),
            true,
        )
    };

    // The frozen search arm rejects a cursor at its input schema. The UI
    // on that same server supports the argument and reaches the backend check.
    let a = json!({"query": "func", "mode": "matches", "cursor": "malformed"});
    let frozen = call(&c, "search_code", &a);
    assert_eq!(frozen["err"]["error"]["code"], "invalid_argument");
    assert_eq!(
        frozen["err"]["error"]["hint"],
        "see the tool's input schema"
    );

    for cursor in ["malformed", "lfc1.AAAAAAAAAAAAAAAAAAAAAA"] {
        let a = json!({"query": "func", "mode": "matches", "cursor": cursor});
        let err = ui_search(&a).unwrap_err().to_json();
        assert_eq!(err["error"]["code"], "invalid_argument", "{err}");
        assert_eq!(
            err["error"]["detail"], "cursor is not available on this server's search backend",
            "{err}"
        );
        assert_eq!(err["error"]["hint"], "drop cursor, or raise k", "{err}");
    }
    assert!(st.lock().unwrap().queries.is_empty());

    let v = ui_search(&json!({"query": "func", "mode": "matches"})).unwrap();
    assert!(v.structured["results"].is_array());
    assert!(!st.lock().unwrap().queries.is_empty());
}

#[test]
fn reply_conversion_and_placeholders() {
    let (url, st) = stub();
    let z = connect(&url);
    assert_eq!(
        z.placeholders().keys().collect::<Vec<_>>(),
        [&("fixtures/edge".to_string(), "refs/heads/main".to_string())]
    );
    let c = core_of(z);
    let files = || {
        vec![
            file(
                "fixtures/alpha",
                &["refs/heads/main", "refs/heads/feature-x", "refs/heads/nope"],
                "src/main.go",
                &[(25, "func healthHandler(ctx) error {\n"), (3, "x\n")],
            ),
            file(
                "fixtures/alpha-fork",
                &["refs/heads/main"],
                "src/x.go",
                &[(2, "crlf\r\n")],
            ),
            file(
                "fixtures/alpha-fork",
                &["refs/heads/main"],
                "README.md",
                &[(1, "y\n")],
            ),
            file(
                "fixtures/edge",
                &["refs/heads/main"],
                "late_nul.txt",
                &[(1, PLACEHOLDER)],
            ),
        ]
    };
    push(&st, 200, result(files(), json!({})));
    let v = call(
        &c,
        "search_code",
        &json!({"query": "x", "k": null, "refs": ["refs/**"], "response_format": "detailed",
                "scope": {"repos": ["fixtures/alpha", "fixtures/alpha-fork"], "path": "src/**"}}),
    );
    let o = &v["ok"];
    assert_eq!(o["complete"], true, "{v}");
    let got: Vec<(String, String, String, Value)> = o["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["repo"].as_str().unwrap().into(),
                r["ref"].as_str().unwrap().into(),
                r["path"].as_str().unwrap().into(),
                r["lines"].clone(),
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![
            (
                "fixtures/alpha".into(),
                "refs/heads/feature-x".into(),
                "src/main.go".into(),
                json!([[3, "x"], [25, "func healthHandler(ctx) error {"]])
            ),
            (
                "fixtures/alpha".into(),
                "refs/heads/main".into(),
                "src/main.go".into(),
                json!([[3, "x"], [25, "func healthHandler(ctx) error {"]])
            ),
            (
                "fixtures/alpha-fork".into(),
                "refs/heads/main".into(),
                "src/x.go".into(),
                json!([[2, "crlf\r"]])
            ),
        ]
    );
    let q = st.lock().unwrap().queries.pop().unwrap();
    assert_eq!(
        q,
        r#"case:yes (repo:"^fixtures/alpha$" or repo:"^fixtures/alpha\\-fork$") file:"^src/" content:"x""#
    );

    // Default branches: edge@main's late NUL file is searchable for
    // lanternfish and a Zoekt placeholder: disclosed, never silent. The
    // binary placeholder is path-only for both: no shortfall.
    push(&st, 200, result(files(), json!({})));
    let v = call(&c, "search_code", &json!({"query": "x", "mode": "files"}));
    let o = &v["ok"];
    assert_eq!(o["complete"], false, "{v}");
    assert_eq!(o["truncation_reason"]["kind"], "budget");
    assert_eq!(o["exact_topk"], false);
    let ni: Vec<&Value> = o["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["reason"] == "not_indexed")
        .collect();
    assert_eq!(ni.len(), 1, "{v}");
    assert_eq!(
        ni[0]["scope"],
        json!({"repo": "fixtures/edge", "ref": "refs/heads/main"})
    );
    assert_eq!(ni[0]["count"], 1);
    let paths: Vec<&str> = o["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, ["src/main.go", "README.md", "src/x.go"], "{v}");

    // A filter that excludes the placeholder path: no disclosure.
    push(&st, 200, result(files(), json!({})));
    let v = call(
        &c,
        "search_code",
        &json!({"query": "x", "mode": "files", "scope": {"path": "src/**"}}),
    );
    assert_eq!(v["ok"]["complete"], true, "{v}");
}

/// An altered line keeps its own bytes, in a search and in a count.
#[test]
fn altered_lines_keep_their_own_bytes() {
    let (url, st) = stub();
    let core = core_of(connect(&url));
    let raw = b"caf\xe9 func";
    for _ in 0..2 {
        let mut f = file(
            "fixtures/alpha",
            &["refs/heads/main"],
            "src/main.go",
            &[(25, "")],
        );
        f["LineMatches"][0]["Line"] = json!(b64(raw));
        push(&st, 200, result(vec![f], json!({})));
    }
    let own = (25, raw.to_vec());
    assert_eq!(alt::raw_lines(&core, "func"), (vec![own.clone()], own));
}

#[test]
fn completeness_from_stats_and_errors() {
    let (url, st) = stub();
    let c = core_of(connect(&url));
    let a = json!({"query": "x", "mode": "files", "refs": ["refs/**"],
                   "scope": {"repos": ["fixtures/alpha"]}});
    let alpha_refs = 5;

    push(&st, 200, result(vec![], json!({"FilesSkipped": 1})));
    let v = call(&c, "search_code", &a);
    let s = skipped(&v);
    assert_eq!(s.len(), alpha_refs, "{v}");
    assert!(
        s.iter()
            .all(|e| e.0 == "backend_error" && e.1 == "fixtures/alpha")
    );
    assert_eq!(v["ok"]["complete"], false);

    for extra in [
        json!({"FilesSkippedDueToCancellation": 3}),
        json!({"ShardsSkipped": 1, "Crashes": 0}),
        json!({"Crashes": 2}),
    ] {
        let want = if extra.get("FilesSkippedDueToCancellation").is_some() {
            "budget"
        } else {
            "backend_error"
        };
        push(&st, 200, result(vec![], extra.clone()));
        let v = call(&c, "search_code", &a);
        assert!(skipped(&v).iter().all(|e| e.0 == want), "{extra}: {v}");
        assert_eq!(skipped(&v).len(), alpha_refs);
        assert_eq!(v["ok"]["truncation_reason"]["kind"], "budget");
    }

    // A Zoekt deadline is a 500: a budget shortfall, not an error.
    push(&st, 500, json!({"Error": "context deadline exceeded"}));
    let v = call(&c, "search_code", &a);
    assert_eq!(v["ok"]["complete"], false, "{v}");
    assert!(skipped(&v).iter().all(|e| e.0 == "budget"));
    assert_eq!(v["ok"]["results"], json!([]));

    // repo_counts: the refs are inexact rows.
    push(&st, 500, json!({"Error": "context deadline exceeded"}));
    let v = call(
        &c,
        "search_code",
        &json!({"query": "x", "mode": "repo_counts", "refs": ["refs/**"],
                "scope": {"repos": ["fixtures/alpha"]}}),
    );
    let rows = v["ok"]["results"].as_array().unwrap();
    assert_eq!(rows.len(), alpha_refs, "{v}");
    assert!(rows.iter().all(|r| r["exact"] == false));

    // The query parser: invalid_query, the pattern not echoed from Zoekt.
    push(
        &st,
        400,
        json!({"Error": "error parsing regexp: invalid named capture"}),
    );
    let v = call(&c, "search_code", &a);
    assert_eq!(v["err"]["error"]["code"], "invalid_query", "{v}");
    assert!(!v.to_string().contains("named capture"));

    // Anything else: internal, nothing leaked.
    push(&st, 500, json!({"Error": "boom: /secret/path"}));
    let v = call(&c, "search_code", &a);
    assert_eq!(v["err"]["error"]["code"], "internal", "{v}");
    assert!(!v.to_string().contains("secret"));
    push(&st, 200, json!({"Error": "boom"}));
    assert_eq!(
        call(&c, "search_code", &a)["err"]["error"]["code"],
        "internal"
    );
    let bad = json!({"Result": {"Files": [{"FileName": "src/main.go", "Repository": "fixtures/alpha",
        "Branches": ["refs/heads/main"], "LineMatches": [{"Line": "a$==", "LineNumber": 1}]}]}});
    push(&st, 200, bad);
    let v = call(
        &c,
        "search_code",
        &json!({"query": "x", "scope": {"repos": ["fixtures/alpha"]}}),
    );
    assert_eq!(
        v["err"]["error"]["code"], "internal",
        "malformed base64: {v}"
    );
    push(&st, 200, json!("not an object"));
    assert_eq!(
        call(&c, "search_code", &a)["err"]["error"]["code"],
        "internal"
    );
}

#[test]
fn reply_cap_is_a_budget_shortfall() {
    let (url, st) = stub();
    let mut z = connect(&url);
    z.set_max_reply_bytes(300);
    let c = core_of(z);
    let big: Vec<Value> = (0..20)
        .map(|i| {
            file(
                "fixtures/alpha",
                &["refs/heads/main"],
                &format!("f{i}.go"),
                &[(1, "x\n")],
            )
        })
        .collect();
    push(&st, 200, result(big, json!({})));
    let v = call(
        &c,
        "search_code",
        &json!({"query": "x", "refs": ["refs/**"]}),
    );
    assert_eq!(v["ok"]["complete"], false, "{v}");
    assert_eq!(v["ok"]["results"], json!([]));
    assert!(skipped(&v).iter().any(|e| e.0 == "budget"));
}

#[test]
fn pins_drift_and_missing_refs() {
    let (url, st) = stub();
    st.lock().unwrap().list = list_of(&[], &[("fixtures/alpha", "refs/heads/main")]);
    let e = ZoektBackend::connect(&url, fixture().snap.as_ref()).unwrap_err();
    assert!(
        format!("{e:#}").contains("fixtures/alpha@refs/heads/main"),
        "{e:#}"
    );

    // A missing branch (Zoekt's 64-branch cap): ref_not_indexed.
    st.lock().unwrap().list = list_of(&[("fixtures/alpha", "refs/heads/feature-x")], &[]);
    let mut z = connect(&url);
    assert_eq!(z.missing_refs().len(), 1);
    z.set_recheck(Duration::ZERO);
    let c = core_of(z);
    let v = call(
        &c,
        "search_code",
        &json!({"query": "x", "refs": ["refs/heads/*"], "scope": {"repos": ["fixtures/alpha"]}}),
    );
    assert_eq!(
        skipped(&v),
        [(
            "ref_not_indexed".to_string(),
            "fixtures/alpha".to_string(),
            "refs/heads/feature-x".to_string()
        )],
        "{v}"
    );
    assert_eq!(v["ok"]["complete"], false);

    // Drift seen on the recheck: every later call is refused.
    st.lock().unwrap().list = list_of(
        &[("fixtures/alpha", "refs/heads/feature-x")],
        &[("fixtures/vendorer", "refs/heads/trunk")],
    );
    let a = json!({"query": "x"});
    assert_eq!(
        call(&c, "search_code", &a)["err"]["error"]["code"],
        "internal"
    );
    st.lock().unwrap().list = list_of(&[("fixtures/alpha", "refs/heads/feature-x")], &[]);
    assert_eq!(
        call(&c, "search_code", &a)["err"]["error"]["code"],
        "internal"
    );
}

// ------------------------------------------------------------------ binary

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

const TOKEN: &str = "tok-alice-0123456789";

/// Manifest, index and token files for the binary.
fn files(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let f = fixture();
    let m = dir.join("manifest.json");
    std::fs::write(&m, serde_json::to_vec(&f.manifest).unwrap()).unwrap();
    let tokens = dir.join("tokens.json");
    let t = json!({"tokens": [
        {"blake3": token_hash_hex(TOKEN), "principal": {"id": "alice", "display": "alice@example.test"}},
    ]});
    std::fs::write(&tokens, t.to_string()).unwrap();
    std::fs::set_permissions(&tokens, std::fs::Permissions::from_mode(0o600)).unwrap();
    (m, f.root.join("idx"), tokens)
}

fn serve(dir: &Path, extra: &[&str]) -> Command {
    let (m, idx, tokens) = files(dir);
    let mut c = Command::new(env!("CARGO_BIN_EXE_lanternfish-server"));
    c.args(["serve", "--listen", "127.0.0.1:0", "--manifest"])
        .arg(m)
        .arg("--index")
        .arg(idx)
        .arg("--tokens")
        .arg(tokens)
        .args(extra);
    c
}

fn spawn(dir: &Path, extra: &[&str]) -> Server {
    let mut child = serve(dir, extra)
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
    Server { child, addr }
}

/// One HTTP/1.1 request; `(status, body)`. Chunked bodies are not
/// expected (JSON responses carry a length).
fn request(addr: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> (u16, Vec<u8>) {
    request_with("POST", addr, path, headers, body)
}

fn request_with(
    method: &str,
    addr: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, Vec<u8>) {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    // One write: a server that refuses by the head alone may close before a
    // second one arrives, and that resets the connection.
    s.write_all(&[req.as_bytes(), body].concat()).unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).unwrap();
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&raw[..end]).to_string();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    let mut body = raw[end + 4..].to_vec();
    if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        let mut out = Vec::new();
        let mut b = body.as_slice();
        loop {
            let nl = b.windows(2).position(|w| w == b"\r\n").unwrap();
            let n =
                usize::from_str_radix(std::str::from_utf8(&b[..nl]).unwrap().trim(), 16).unwrap();
            b = &b[nl + 2..];
            if n == 0 {
                break;
            }
            out.extend_from_slice(&b[..n]);
            b = &b[n + 2..];
        }
        body = out;
    }
    (status, body)
}

fn mcp(addr: &str, msg: &Value) -> Value {
    let auth = format!("Bearer {TOKEN}");
    let mut h = vec![
        ("Content-Type", "application/json"),
        ("Accept", "application/json, text/event-stream"),
        ("Authorization", auth.as_str()),
    ];
    if msg["method"] != "initialize" {
        h.push(("MCP-Protocol-Version", "2025-06-18"));
    }
    let (status, body) = request(addr, "/mcp", &h, msg.to_string().as_bytes());
    assert!(status == 200 || status == 202, "{status}");
    serde_json::from_slice(&body).unwrap_or(Value::Null)
}

#[test]
fn binary_serves_the_identical_toolset() {
    let (url, _st) = stub();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let srv = spawn(
        dir.path(),
        &["--arm", "search", "--backend", "zoekt", "--zoekt-url", &url],
    );
    let init = mcp(
        &srv.addr,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "alt", "version": "0"}}}),
    );
    mcp(
        &srv.addr,
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    );
    let list = mcp(
        &srv.addr,
        &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    );
    // I1: byte for byte the --arm search golden files. Read only: a bless
    // run must never write the frozen files from the alt path.
    let golden = |name: &str| {
        std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/golden")
                .join(name),
        )
        .unwrap()
    };
    assert_eq!(
        golden::tools_text(&list["result"]["tools"]),
        golden("tools_list_search.json")
    );
    assert_eq!(
        init["result"]["instructions"].as_str().unwrap(),
        golden("instructions_search.txt")
    );
    let r = mcp(
        &srv.addr,
        &json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": {"name": "search_code", "arguments": {"query": "x", "mode": "files",
                                                                "scope": {"path": "src/**"}}}}),
    );
    assert_eq!(r["result"]["structuredContent"]["complete"], true, "{r}");

    // The Zoekt-shaped harness endpoint runs the lanternfish engine: 404.
    let auth = format!("Bearer {TOKEN}");
    let (status, body) = request(
        &srv.addr,
        "/api/search",
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        br#"{"Q":"x"}"#,
    );
    assert_eq!(status, 404, "{}", String::from_utf8_lossy(&body));
}

/// `(tools/list text after the golden key sort, raw tools/list result,
/// instructions)` of a running server.
fn toolset(addr: &str) -> (String, Value, String) {
    let init = mcp(
        addr,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "alt", "version": "0"}}}),
    );
    mcp(
        addr,
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    );
    let list = mcp(
        addr,
        &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    );
    (
        golden::tools_text(&list["result"]["tools"]),
        list["result"].clone(),
        init["result"]["instructions"].as_str().unwrap().to_string(),
    )
}

/// I1 across all three backends: lanternfish, zoekt (uncapped and as
/// deployed) and rg serve the same `--arm search` toolset, equal to the
/// frozen golden files.
#[test]
fn three_backends_serve_byte_identical_toolsets() {
    let (url, _st) = stub();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let (m, _, _) = files(dir.path());
    let co = dir.path().join("co");
    let out = Command::new(env!("CARGO_BIN_EXE_lanternfish-rg-checkouts"))
        .arg("--manifest")
        .arg(&m)
        .arg("--out")
        .arg(&co)
        .args(["--min-free-gb", "0"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let co = co.to_str().unwrap();
    let servers = [
        spawn(dir.path(), &["--arm", "search"]),
        spawn(
            dir.path(),
            &["--arm", "search", "--backend", "zoekt", "--zoekt-url", &url],
        ),
        spawn(
            dir.path(),
            &["--arm", "search", "--backend", "rg", "--checkouts", co],
        ),
        // Zoekt as deployed: the caps change no byte of the surface.
        spawn(
            dir.path(),
            &[
                "--arm",
                "search",
                "--backend",
                "zoekt",
                "--zoekt-url",
                &url,
                "--zoekt-limits",
                "topk-shard:300",
                "--zoekt-build",
                "re2",
                "--zoekt-re2-threshold",
                "32768",
            ],
        ),
    ];
    let sets: Vec<(String, Value, String)> = servers.iter().map(|s| toolset(&s.addr)).collect();
    let golden = |name: &str| {
        std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/golden")
                .join(name),
        )
        .unwrap()
    };
    for (i, (text, raw, instr)) in sets.iter().enumerate() {
        assert_eq!(*text, golden("tools_list_search.json"), "backend {i}");
        assert_eq!(*instr, golden("instructions_search.txt"), "backend {i}");
        assert_eq!(*raw, sets[0].1, "backend {i}");
    }
    // The rg server answers search_code from rg, and /api/search is 404.
    let r = mcp(
        &servers[2].addr,
        &json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": {"name": "search_code", "arguments": {"query": "healthHandler",
                                                                "mode": "files"}}}),
    );
    assert_eq!(r["result"]["structuredContent"]["complete"], true, "{r}");
    assert!(
        !r["result"]["structuredContent"]["results"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let auth = format!("Bearer {TOKEN}");
    let (status, _) = request(
        &servers[2].addr,
        "/api/search",
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        br#"{"Q":"x"}"#,
    );
    assert_eq!(status, 404);

    // Identity reports the limits and the declared build.
    let identity = |s: &Server| {
        let (status, body) = request_with(
            "GET",
            &s.addr,
            "/v1/identity",
            &[("Authorization", &auth)],
            b"",
        );
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        serde_json::from_slice::<Value>(&body).unwrap()
    };
    let capped = identity(&servers[3]);
    assert_eq!(
        capped["backend_config"]["zoekt_limits"], "topk-shard:300",
        "{capped}"
    );
    assert_eq!(capped["backend_config"]["zoekt_build"], "re2", "{capped}");
    assert_eq!(
        capped["backend_config"]["zoekt_re2_threshold"], 32768,
        "{capped}"
    );
    let plain = identity(&servers[1]);
    assert_eq!(plain["backend_config"]["zoekt_limits"], "unlimited");
    assert_eq!(plain["backend_config"]["zoekt_build"], "undeclared");
    assert!(
        plain["backend_config"]["zoekt_re2_threshold"].is_null(),
        "{plain}"
    );
}

#[test]
fn cli_refusals() {
    let (url, _st) = stub();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let vis = dir.path().join("vis.json");
    std::fs::write(&vis, r#"{"principals": {}}"#).unwrap();
    let vis = vis.to_str().unwrap();
    let z = ["--backend", "zoekt", "--zoekt-url", url.as_str()];
    let cases: Vec<(Vec<&str>, &str)> = vec![
        (z.to_vec(), "serves only --arm search"),
        (
            [&z[..], &["--arm", "default"]].concat(),
            "serves only --arm search",
        ),
        (
            [&z[..], &["--arm", "search", "--visibility", vis]].concat(),
            "AllVisible only",
        ),
        (
            [&z[..], &["--arm", "search", "--watch-current", "5"]].concat(),
            "--watch-current",
        ),
        (
            [&z[..], &["--arm", "search", "--budget-profile", "parity"]].concat(),
            "--budget-profile",
        ),
        (
            [&z[..], &["--arm", "search", "--alt-deadline-secs", "0"]].concat(),
            "at least 1",
        ),
        (
            vec!["--backend", "zoekt", "--arm", "search"],
            "needs --zoekt-url",
        ),
        (vec!["--zoekt-url", url.as_str()], "needs --backend zoekt"),
        (
            vec!["--alt-deadline-secs", "5"],
            "needs --backend zoekt or rg",
        ),
        (
            vec!["--backend", "rg", "--arm", "search"],
            "needs --checkouts",
        ),
        (
            vec![
                "--backend",
                "rg",
                "--arm",
                "search",
                "--zoekt-url",
                url.as_str(),
            ],
            "needs --backend zoekt",
        ),
        (vec!["--checkouts", "/nonexistent"], "needs --backend rg"),
        (
            vec!["--backend", "rg", "--arm", "deps1", "--checkouts", "/x"],
            "serves only --arm search",
        ),
        (
            vec![
                "--backend",
                "rg",
                "--arm",
                "search",
                "--checkouts",
                "/nonexistent",
            ],
            "--backend rg",
        ),
        (vec!["--backend", "elastic"], "unknown --backend"),
        (
            vec!["--zoekt-limits", "topk-shard:300"],
            "--zoekt-limits needs --backend zoekt",
        ),
        (
            vec!["--backend", "rg", "--arm", "search", "--zoekt-build", "go"],
            "--zoekt-build needs --backend zoekt",
        ),
        (
            [
                &z[..],
                &["--arm", "search", "--zoekt-limits", "topk-shard:0"],
            ]
            .concat(),
            "unknown --zoekt-limits",
        ),
        (
            [&z[..], &["--arm", "search", "--zoekt-limits", "defaults"]].concat(),
            "unknown --zoekt-limits",
        ),
        (
            [&z[..], &["--arm", "search", "--zoekt-build", "cgo"]].concat(),
            "unknown --zoekt-build",
        ),
        // The RE2 threshold is declared with the re2 build, and only then.
        (
            [&z[..], &["--arm", "search", "--zoekt-build", "re2"]].concat(),
            "--zoekt-build re2 needs --zoekt-re2-threshold",
        ),
        (
            [
                &z[..],
                &[
                    "--arm",
                    "search",
                    "--zoekt-build",
                    "go",
                    "--zoekt-re2-threshold",
                    "32768",
                ],
            ]
            .concat(),
            "--zoekt-re2-threshold needs --zoekt-build re2",
        ),
        (
            [&z[..], &["--arm", "search", "--zoekt-re2-threshold", "0"]].concat(),
            "--zoekt-re2-threshold needs --zoekt-build re2",
        ),
        (
            vec![
                "--backend",
                "rg",
                "--arm",
                "search",
                "--zoekt-re2-threshold",
                "1",
            ],
            "--zoekt-re2-threshold needs --zoekt-build re2",
        ),
        (
            vec![
                "--backend",
                "zoekt",
                "--arm",
                "search",
                "--zoekt-url",
                "http://10.1.2.3:6070",
            ],
            "not a loopback",
        ),
    ];
    for (args, want) in cases {
        let out = serve(dir.path(), &args).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?} was accepted");
        assert!(err.contains(want), "{args:?}: {err}");
    }
}

#[test]
fn nothing_the_agent_sees_names_the_engine() {
    // Every request of the seam battery, as search_code and as
    // explain_query, through `call`'s neutrality check (thesis-test §17.2);
    // the forced shortfalls and errors are in the tests above, which go
    // through the same check.
    let (url, st) = stub();
    st.lock().unwrap().list = list_of(&[("fixtures/alpha", "refs/heads/feature-x")], &[]);
    let c = core_of(connect(&url));
    let before = alt::NEUTRAL_CHECKS.load(std::sync::atomic::Ordering::Relaxed);
    let battery = alt::search_battery();
    for a in &battery {
        push(&st, 200, result(vec![], json!({})));
        call(&c, "search_code", a);
        call(&c, "explain_query", a);
    }
    // ref_not_indexed and not_indexed together, with their hints.
    push(&st, 200, result(vec![], json!({})));
    let v = call(
        &c,
        "search_code",
        &json!({"query": "x", "refs": ["refs/**"]}),
    );
    // Beside the path-only counts every path-less answer carries (R114).
    let reasons: std::collections::BTreeSet<String> = skipped(&v)
        .into_iter()
        .map(|e| e.0)
        .filter(|r| !lanternfish_server::meta::is_path_only(r))
        .collect();
    assert_eq!(
        reasons,
        ["not_indexed", "ref_not_indexed"]
            .map(String::from)
            .into_iter()
            .collect(),
        "{v}"
    );
    let after = alt::NEUTRAL_CHECKS.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        after - before > 2 * battery.len() as u64,
        "{before} {after}"
    );
}

// ------------------------------------------------------- capped profile

fn capped_core(url: &str, limits: &str) -> lanternfish_server::core::Core {
    let mut z = connect(url);
    z.set_limits(limits.parse().unwrap());
    core_of(z)
}

/// `n` one-line documents on alpha's main branch: `src/f<i>.go`.
fn docs(n: usize) -> Vec<Value> {
    (0..n)
        .map(|i| {
            file(
                "fixtures/alpha",
                &["refs/heads/main"],
                &format!("src/f{i}.go"),
                &[(1, "x\n")],
            )
        })
        .collect()
}

/// The `Opts` of the last `/api/search`.
fn last_opts(st: &St) -> Value {
    st.lock().unwrap().bodies.last().unwrap()["Opts"].clone()
}

#[test]
fn capped_requests_have_the_p1_prep_shape() {
    let (url, st) = stub();
    let capped = capped_core(&url, "topk-shard:300");
    let plain = capped_core(&url, "unlimited");
    let wall = 60_000_000_000u64;
    let unlimited = json!({
        "ShardMaxMatchCount": 1u64 << 40, "TotalMaxMatchCount": 1u64 << 40,
        "MaxDocDisplayCount": 0, "MaxMatchDisplayCount": 0, "NumContextLines": 0,
        "ChunkMatches": false, "MaxWallTime": wall,
    });
    // Top-k, matches and files: TopkShardCap(300) with MaxDocDisplayCount k.
    for mode in ["matches", "files"] {
        call(
            &capped,
            "search_code",
            &json!({"query": "x", "mode": mode, "k": 7}),
        );
        assert_eq!(
            last_opts(&st),
            json!({
                "ShardMaxMatchCount": 300, "TotalMaxMatchCount": 3000,
                "MaxDocDisplayCount": 7, "MaxMatchDisplayCount": 0, "NumContextLines": 0,
                "ChunkMatches": false, "MaxWallTime": wall,
            }),
            "{mode}"
        );
    }
    // Exhaustive calls stay uncapped (batch: five times the deadline).
    let mut batch = unlimited.clone();
    batch["MaxWallTime"] = json!(5 * wall);
    for a in [
        json!({"query": "x", "k": null}),
        json!({"query": "x", "mode": "repo_counts"}),
    ] {
        call(&capped, "search_code", &a);
        assert_eq!(last_opts(&st), batch, "{a}");
    }
    // The default profile never caps.
    call(&plain, "search_code", &json!({"query": "x", "k": 7}));
    assert_eq!(last_opts(&st), unlimited);
    // Bad limits are refused.
    for bad in ["topk-shard:0", "topk-shard:x", "defaults", "adaptive", ""] {
        assert!(
            bad.parse::<lanternfish_server::alt::zoekt::ZoektLimits>()
                .is_err(),
            "{bad}"
        );
    }
}

#[test]
fn a_capped_reply_that_may_hold_less_is_budget() {
    let (url, st) = stub();
    let capped = capped_core(&url, "topk-shard:300");
    let plain = capped_core(&url, "unlimited");
    let alpha_refs = 5;
    let a = json!({"query": "x", "mode": "files", "k": 3, "refs": ["refs/**"],
                   "scope": {"repos": ["fixtures/alpha"]}});
    let budget = |v: &Value, label: &str| {
        let o = &v["ok"];
        assert_eq!(o["complete"], false, "{label}: {v}");
        assert_eq!(o["exact_topk"], false, "{label}: {v}");
        assert_eq!(o["truncation_reason"]["kind"], "budget", "{label}: {v}");
        let s = skipped(v);
        assert_eq!(s.len(), alpha_refs, "{label}: {v}");
        assert!(s.iter().all(|e| e.0 == "budget"), "{label}: {v}");
    };

    // Fewer than k documents, nothing moved: the whole match set, so the
    // uncapped answer exactly.
    for (n, extra) in [
        (2, json!({"MatchCount": 2})),
        (0, json!({})),
        (2, json!({"MatchCount": 2999})),
    ] {
        push(&st, 200, result(docs(n), extra.clone()));
        let c = call(&capped, "search_code", &a);
        push(&st, 200, result(docs(n), extra.clone()));
        let p = call(&plain, "search_code", &a);
        assert_eq!(c, p, "{n} {extra}");
        assert_eq!(c["ok"]["complete"], true, "{c}");
    }

    // Each condition alone.
    let cases: Vec<(&str, Value)> = vec![
        ("k documents", result(docs(3), json!({}))),
        ("FileCount past the documents", {
            let mut r = result(docs(2), json!({}));
            r["Result"]["FileCount"] = json!(9);
            r
        }),
        ("FilesSkipped", result(docs(2), json!({"FilesSkipped": 4}))),
        (
            "ShardsSkipped",
            result(docs(2), json!({"ShardsSkipped": 1})),
        ),
        (
            "cancellation",
            result(docs(2), json!({"FilesSkippedDueToCancellation": 1})),
        ),
        (
            "MatchCount at the total cap",
            result(docs(2), json!({"MatchCount": 3000})),
        ),
        ("no FileCount", json!({"Result": {"Files": docs(1)}})),
    ];
    for (label, reply) in cases {
        push(&st, 200, reply);
        let v = call(&capped, "search_code", &a);
        budget(&v, label);
        // What came back is still shown.
        assert!(
            !v["ok"]["results"].as_array().unwrap().is_empty(),
            "{label}: {v}"
        );
    }

    // Uncapped, the same skips are an engine fault; under caps a crash
    // still is.
    push(&st, 200, result(docs(2), json!({"FilesSkipped": 4})));
    let v = call(&plain, "search_code", &a);
    assert!(skipped(&v).iter().all(|e| e.0 == "backend_error"), "{v}");
    push(&st, 200, result(docs(2), json!({"Crashes": 1})));
    let v = call(&capped, "search_code", &a);
    assert!(skipped(&v).iter().all(|e| e.0 == "backend_error"), "{v}");
    assert_eq!(v["ok"]["complete"], false);
}

#[test]
fn local_filtering_never_turns_a_capped_reply_silently_short() {
    let (url, st) = stub();
    let capped = capped_core(&url, "topk-shard:300");
    // k documents, two of which the scope's path filter drops and one on a
    // branch outside the scope: one group survives, and more matching
    // files may exist. Never a complete one-row answer.
    let reply = || {
        result(
            vec![
                file(
                    "fixtures/alpha",
                    &["refs/heads/main"],
                    "src/a.go",
                    &[(1, "x\n")],
                ),
                file(
                    "fixtures/alpha",
                    &["refs/heads/main"],
                    "README.md",
                    &[(1, "x\n")],
                ),
                file(
                    "fixtures/alpha",
                    &["refs/heads/nope"],
                    "src/b.go",
                    &[(1, "x\n")],
                ),
            ],
            json!({}),
        )
    };
    push(&st, 200, reply());
    let a = json!({"query": "x", "mode": "files", "k": 3,
                   "scope": {"repos": ["fixtures/alpha"], "path": "src/**"}});
    let v = call(&capped, "search_code", &a);
    assert_eq!(v["ok"]["results"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!(v["ok"]["complete"], false, "{v}");
    assert_eq!(v["ok"]["truncation_reason"]["kind"], "budget");

    // One document on three branches with k = 2: Zoekt returned its whole
    // match set, so the canonical cut is exact (k_limit, exact_topk).
    push(
        &st,
        200,
        result(
            vec![file(
                "fixtures/alpha",
                &[
                    "refs/heads/main",
                    "refs/heads/feature-x",
                    "refs/heads/release-1.0",
                ],
                "src/a.go",
                &[(1, "x\n")],
            )],
            json!({"MatchCount": 1}),
        ),
    );
    let v = call(
        &capped,
        "search_code",
        &json!({"query": "x", "mode": "files", "k": 2, "refs": ["refs/**"],
                "scope": {"repos": ["fixtures/alpha"]}}),
    );
    assert_eq!(v["ok"]["results"].as_array().unwrap().len(), 2, "{v}");
    assert_eq!(v["ok"]["truncation_reason"]["kind"], "k_limit", "{v}");
    assert_eq!(v["ok"]["exact_topk"], true, "{v}");
}

#[test]
fn per_repo_limit_under_caps() {
    let (url, st) = stub();
    let capped = capped_core(&url, "topk-shard:300");
    let plain = capped_core(&url, "unlimited");
    let a = json!({"query": "x", "mode": "files", "k": 3, "per_repo_limit": 1,
                   "scope": {"repos": ["fixtures/alpha"]}});
    // The capped request is the same with or without per_repo_limit.
    push(&st, 200, result(docs(3), json!({})));
    let v = call(&capped, "search_code", &a);
    assert_eq!(last_opts(&st)["MaxDocDisplayCount"], 3);
    assert_eq!(v["ok"]["truncation_reason"]["kind"], "budget", "{v}");
    assert_eq!(v["ok"]["complete"], false);
    // Fewer than k documents: the replay over the whole set, as uncapped.
    push(&st, 200, result(docs(2), json!({"MatchCount": 2})));
    let c = call(&capped, "search_code", &a);
    push(&st, 200, result(docs(2), json!({"MatchCount": 2})));
    let p = call(&plain, "search_code", &a);
    assert_eq!(c, p);
    assert_eq!(c["ok"]["truncation_reason"]["kind"], "repo_cap", "{c}");
}

/// R123 (alt audit F3): a 200 reply without `Result` (a version drift or
/// a wrong endpoint) fails closed as `internal`, never an empty complete
/// answer.
#[test]
fn a_reply_without_result_is_internal() {
    let (url, st) = stub();
    let c = core_of(connect(&url));
    let a = json!({"query": "x", "scope": {"repos": ["fixtures/alpha"]}});
    for body in [json!({}), json!({"Result": null}), json!({"Error": ""})] {
        push(&st, 200, body.clone());
        let v = call(&c, "search_code", &a);
        assert_eq!(v["err"]["error"]["code"], "internal", "{body}: {v}");
    }
}

/// R123 review LOW-2: the `.sourcegraph/ignore` check is remembered per
/// commit, not per ref name. One backend serves two snapshots in which
/// `h/zi@refs/heads/main` names different commits, the second with the
/// file: the second answer discloses the ref, though the first cached
/// "no ignore file" under the same name.
#[test]
fn sourcegraph_ignore_cache_is_keyed_by_commit() {
    let dir = tempfile::tempdir().unwrap();
    let snap_of = |name: &str, with_ignore: bool| {
        let mut files = vec![("src/b.txt", "needle two\n".to_string())];
        if with_ignore {
            files.push((".sourcegraph/ignore", "vendor\n".to_string()));
            files.push(("vendor/a.txt", "needle one\n".to_string()));
        }
        let root = dir.path().join(name);
        let m = corpus::make_corpus(
            &root.join("mirrors"),
            "r123",
            vec![("h/zi", "main", vec![("main", files)])],
        );
        corpus::build_index(&m, &root.join("idx"))
    };
    let before = snap_of("before", false);
    let after = snap_of("after", true);
    let (url, st) = stub();
    {
        let mut s = st.lock().unwrap();
        let rf = &before.refs()[0];
        s.list = json!({"List": {"Repos": [{"Repository": {"Name": "h/zi",
            "Branches": [{"Name": rf.name, "Version": rf.commit}]}}]}});
        s.placeholders = result(vec![], json!({}));
    }
    let b = Arc::new(ZoektBackend::connect(&url, before.as_ref()).unwrap());
    let (c1, _) = alt_core(&before, AltBackend::new(b.clone()));
    let (c2, _) = alt_core(&after, AltBackend::new(b));
    let a = json!({"query": "needle", "k": null});
    let v1 = call(&c1, "search_code", &a);
    assert!(
        !skipped(&v1).iter().any(|(r, _, _)| r == "not_indexed"),
        "{v1}"
    );
    let v2 = call(&c2, "search_code", &a);
    assert!(
        skipped(&v2)
            .iter()
            .any(|(r, repo, _)| r == "not_indexed" && repo == "h/zi"),
        "the cached answer of the other commit was reused: {v2}"
    );
    assert_eq!(v2["ok"]["complete"], false, "{v2}");
}
