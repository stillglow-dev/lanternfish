//! `GET /v1/identity` (design thesis-test §7.1, slice 1) on the fixtures,
//! in process, for every backend:
//! - the lanternfish, Zoekt (stub webserver) and rg backends report the
//!   same `manifest_sha256` and `catalog_refs_digest`, and an engine digest
//!   equal to the catalog's with nothing missing;
//! - rg over `--refs default` checkouts and a Zoekt that lacks a branch
//!   report the right `engine_refs_missing` and a different engine digest;
//! - an unauthenticated request gets the uniform 401; a server without
//!   identity info (or with `--visibility`) gets the fixed refusal;
//! - the record names no repo and no ref;
//! - the exact MCP request shape the evaluation harness sends for its
//!   surface hash (`initialize`, then `tools/list`, `Host` with a port)
//!   succeeds.

#[path = "support/alt.rs"]
mod alt;
#[path = "support/fixture_dir.rs"]
mod dirs;
use dirs::fixture_dir;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use alt::{alt_core, fixture, native_core};
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use lanternfish_server::alt::AltBackend;
use lanternfish_server::alt::checkouts::{BuildOpts, RefSelection, build};
use lanternfish_server::alt::rg::{RgBackend, rg_binary};
use lanternfish_server::alt::zoekt::ZoektBackend;
use lanternfish_server::core::Core;
use lanternfish_server::http::{HttpConfig, router};
use lanternfish_server::identity::{IdentityInfo, refs_digest, sha256_file};
use lanternfish_server::principal::{StaticTokens, token_hash_hex};
use serde_json::{Map, Value, json};

const TOKEN: &str = "identity-test-token";

// ------------------------------------------------------------ servers

fn serve(core: Core, info: Option<IdentityInfo>) -> String {
    let auth = Arc::new(
        StaticTokens::from_json_str(
            &json!({"tokens": [{"blake3": token_hash_hex(TOKEN),
                                "principal": {"id": "eval-agent", "display": "eval@example.test"}}]})
            .to_string(),
        )
        .unwrap(),
    );
    let cfg = HttpConfig {
        identity: info.map(Arc::new),
        ..HttpConfig::default()
    };
    let app = router(Arc::new(core), auth, &cfg);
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

fn info() -> IdentityInfo {
    let m = fixture()
        .root
        .join("fixtures")
        .join("fixtures.manifest.json");
    let mut build = Map::new();
    build.insert("binary_sha256".into(), json!("test"));
    IdentityInfo {
        manifest_sha256: Some(sha256_file(&m).unwrap()),
        build,
        all_visible: true,
    }
}

/// One HTTP/1.1 request; `(status, body)`.
fn request(
    addr: &str,
    method: &str,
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
    let head = String::from_utf8(raw[..end].to_vec()).unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    let mut body = raw[end + 4..].to_vec();
    if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        body = dechunk(&body);
    }
    (status, body)
}

fn dechunk(mut b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let nl = b.windows(2).position(|w| w == b"\r\n").unwrap();
        let n = usize::from_str_radix(std::str::from_utf8(&b[..nl]).unwrap().trim(), 16).unwrap();
        if n == 0 {
            return out;
        }
        out.extend_from_slice(&b[nl + 2..nl + 2 + n]);
        b = &b[nl + 2 + n + 2..];
    }
}

fn identity(addr: &str) -> Value {
    let auth = format!("Bearer {TOKEN}");
    let (status, body) = request(
        addr,
        "GET",
        "/v1/identity",
        &[("Authorization", &auth)],
        b"",
    );
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    serde_json::from_slice(&body).unwrap()
}

// ------------------------------------------------------------- zoekt stub

type Listing = Arc<Mutex<Value>>;

async fn list(State(st): State<Listing>) -> (StatusCode, String) {
    (StatusCode::OK, st.lock().unwrap().to_string())
}

async fn search() -> (StatusCode, String) {
    (
        StatusCode::OK,
        json!({"Result": {"Files": [], "FileCount": 0}}).to_string(),
    )
}

/// `/api/list` for every catalog ref at its pin, less `drop`.
fn list_of(drop: &[(&str, &str)]) -> Value {
    let snap = &fixture().snap;
    let mut repos = Vec::new();
    for r in snap.repos() {
        let branches: Vec<Value> = r
            .refs
            .iter()
            .map(|&id| &snap.refs()[id as usize])
            .filter(|rf| !drop.contains(&(r.id.as_str(), rf.name.as_str())))
            .map(|rf| json!({"Name": rf.name, "Version": rf.commit}))
            .collect();
        repos.push(json!({"Repository": {"Name": r.id, "Branches": branches}}));
    }
    json!({"List": {"Repos": repos}})
}

fn zoekt_stub(listing: Value) -> String {
    let st: Listing = Arc::new(Mutex::new(listing));
    let (tx, rx) = std::sync::mpsc::channel();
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
                .with_state(st);
            axum::serve(l, app).await.unwrap();
        });
    });
    format!("http://{}", rx.recv().unwrap())
}

fn zoekt_core(drop: &[(&str, &str)]) -> Core {
    let url = zoekt_stub(list_of(drop));
    let z = ZoektBackend::connect(&url, fixture().snap.as_ref()).unwrap();
    alt_core(&fixture().snap, AltBackend::new(Arc::new(z))).0
}

// ---------------------------------------------------------------- rg

fn checkouts(dir: &Path, refs: RefSelection) {
    checkouts_of(dir, refs, None);
}

fn checkouts_of(dir: &Path, refs: RefSelection, repos: Option<&str>) {
    build(
        &fixture().manifest,
        &BuildOpts {
            out: dir.to_path_buf(),
            refs,
            repos: repos.map(str::to_string),
            min_free_bytes: 0,
            start_check_percent: 100,
            dry_run: false,
            rg: rg_binary(),
            rules: lanternfish_core::SkipRules::LEGACY_D2,
        },
    )
    .unwrap();
}

fn rg_core(dir: &Path) -> Core {
    let b = RgBackend::open_with(dir, fixture().snap.as_ref(), rg_binary()).unwrap();
    alt_core(&fixture().snap, AltBackend::new(Arc::new(b))).0
}

// ---------------------------------------------------------------- tests

fn catalog_digest() -> String {
    let snap = &fixture().snap;
    refs_digest(snap.refs().iter().map(|r| {
        (
            snap.repos()[r.repo as usize].id.as_str(),
            r.name.as_str(),
            r.commit.as_str(),
        )
    }))
}

fn assert_no_names(v: &Value) {
    let text = v.to_string();
    let snap = &fixture().snap;
    for r in snap.repos() {
        assert!(!text.contains(&r.id), "identity names repo {}", r.id);
    }
    for rf in snap.refs() {
        assert!(!text.contains(&rf.name), "identity names ref {}", rf.name);
    }
    assert!(!text.contains("fixtures/"), "{text}");
}

#[test]
fn three_backends_agree_on_the_fixtures() {
    let tmp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let all = tmp.path().join("all");
    checkouts(&all, RefSelection::All);
    let want = catalog_digest();
    let mut seen = Vec::new();
    for (name, core) in [
        ("lanternfish", native_core(&fixture().snap)),
        ("zoekt", zoekt_core(&[])),
        ("rg", rg_core(&all)),
    ] {
        let v = identity(&serve(core, Some(info())));
        assert_eq!(v["backend"], name, "{v}");
        assert_eq!(v["catalog_refs_digest"], want.as_str(), "{name}");
        assert_eq!(v["engine_refs_digest"], want.as_str(), "{name}");
        assert_eq!(v["engine_refs_missing"], 0, "{name}");
        assert_eq!(v["catalog_refs"], fixture().snap.refs().len(), "{name}");
        assert_eq!(v["backend_config"]["arm"], "search", "{name}");
        assert_no_names(&v);
        seen.push(v);
    }
    let m = &seen[0]["manifest_sha256"];
    assert!(m.as_str().is_some_and(|s| s.len() == 64), "{m}");
    assert!(seen.iter().all(|v| &v["manifest_sha256"] == m));
    assert_eq!(seen[1]["backend_config"]["zoekt_limits"], "unlimited");
    assert_eq!(seen[2]["backend_config"]["checkouts_refs"], "all");
    assert!(seen[2]["backend_config"]["alt_deadline_s"].is_u64());
}

#[test]
fn missing_engine_refs_are_counted() {
    let snap = &fixture().snap;
    let want = catalog_digest();
    // rg over default-branch checkouts.
    let tmp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let def = tmp.path().join("default");
    checkouts(&def, RefSelection::Default);
    let non_default = snap
        .refs()
        .iter()
        .enumerate()
        .filter(|(i, r)| snap.repos()[r.repo as usize].default_ref != Some(*i as u32))
        .count();
    assert!(non_default > 0, "the fixtures have non-default refs");
    let v = identity(&serve(rg_core(&def), Some(info())));
    assert_eq!(v["catalog_refs_digest"], want.as_str());
    assert_ne!(v["engine_refs_digest"], want.as_str());
    assert_eq!(v["engine_refs_missing"], non_default);
    // Exactly each repo's default branch: reported as "default", so a
    // declared `--rg-refs default` can be told from any other omission.
    assert_eq!(v["backend_config"]["checkouts_refs"], "default");
    assert_no_names(&v);

    // Every ref of one repo only (a `--repos` subset): "partial", never "all"
    // or "default".
    let first = &snap.repos()[0].id;
    let sub = tmp.path().join("subset");
    checkouts_of(&sub, RefSelection::All, Some(first));
    let v = identity(&serve(rg_core(&sub), Some(info())));
    assert!(v["engine_refs_missing"].as_u64().unwrap() > 0);
    assert_eq!(v["backend_config"]["checkouts_refs"], "partial");
    // The default branches of one repo only: also "partial".
    let sub_def = tmp.path().join("subset-default");
    checkouts_of(&sub_def, RefSelection::Default, Some(first));
    let v = identity(&serve(rg_core(&sub_def), Some(info())));
    assert_eq!(v["backend_config"]["checkouts_refs"], "partial");

    // A Zoekt that lacks one branch.
    let r = &snap.refs()[0];
    let repo = snap.repos()[r.repo as usize].id.clone();
    let v = identity(&serve(
        zoekt_core(&[(repo.as_str(), r.name.as_str())]),
        Some(info()),
    ));
    assert_eq!(v["catalog_refs_digest"], want.as_str());
    assert_ne!(v["engine_refs_digest"], want.as_str());
    assert_eq!(v["engine_refs_missing"], 1);
    let less = refs_digest(snap.refs().iter().skip(1).map(|x| {
        (
            snap.repos()[x.repo as usize].id.as_str(),
            x.name.as_str(),
            x.commit.as_str(),
        )
    }));
    assert_eq!(v["engine_refs_digest"], less.as_str());
}

#[test]
fn refused_without_auth_or_identity() {
    let addr = serve(native_core(&fixture().snap), Some(info()));
    for hdr in [None, Some("Bearer nope"), Some("Basic YWxpY2U6eA==")] {
        let mut hs = Vec::new();
        if let Some(h) = hdr {
            hs.push(("Authorization", h));
        }
        let (status, body) = request(&addr, "GET", "/v1/identity", &hs, b"");
        assert_eq!(status, 401, "{hdr:?}");
        assert!(!String::from_utf8_lossy(&body).contains("manifest"));
    }
    // A server with a restricted view, or with no identity info, refuses.
    let mut restricted = info();
    restricted.all_visible = false;
    let auth = format!("Bearer {TOKEN}");
    for i in [Some(restricted), None] {
        let addr = serve(native_core(&fixture().snap), i);
        let (status, body) = request(
            &addr,
            "GET",
            "/v1/identity",
            &[("Authorization", &auth)],
            b"",
        );
        assert_eq!(status, 404);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["error"]["code"], "identity_unavailable");
    }
}

/// The exact requests `run.py`'s surface hash sends (`mcp_surface` there):
/// no `notifications/initialized`, `MCP-Protocol-Version` on `tools/list`
/// only, `Host: 127.0.0.1:<port>` as through a forwarded port.
#[test]
fn run_py_mcp_request_shape() {
    let addr = serve(native_core(&fixture().snap), Some(info()));
    let auth = format!("Bearer {TOKEN}");
    let base = [
        ("Content-Type", "application/json"),
        ("Accept", "application/json, text/event-stream"),
        ("Authorization", auth.as_str()),
    ];
    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "lanternfish-eval-surface", "version": "1"}}});
    let (status, body) = request(&addr, "POST", "/mcp", &base, init.to_string().as_bytes());
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["result"]["serverInfo"]["name"], "lanternfish");
    assert!(v["result"]["instructions"].is_string());
    let mut h = base.to_vec();
    h.push(("MCP-Protocol-Version", "2025-06-18"));
    let list = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"});
    let (status, body) = request(&addr, "POST", "/mcp", &h, list.to_string().as_bytes());
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let v: Value = serde_json::from_slice(&body).unwrap();
    let names: Vec<&str> = v["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"search_code"), "{names:?}");
    assert!(!names.contains(&"where_else"), "{names:?}");
}

/// The binary: `manifest_sha256` is the SHA-256 of the `--manifest` file
/// bytes, the executable is hashed, and `--visibility` turns the route
/// into the refusal.
#[test]
fn binary_reports_the_manifest_file_bytes() {
    use std::io::BufRead;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};

    let f = fixture();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let m = dir.path().join("manifest.json");
    std::fs::write(&m, serde_json::to_vec(&f.manifest).unwrap()).unwrap();
    let tokens = dir.path().join("tokens.json");
    let t = json!({"tokens": [{"blake3": token_hash_hex(TOKEN),
                               "principal": {"id": "eval-agent", "display": "eval@example.test"}}]});
    std::fs::write(&tokens, t.to_string()).unwrap();
    std::fs::set_permissions(&tokens, std::fs::Permissions::from_mode(0o600)).unwrap();
    let vis = dir.path().join("visibility.json");
    std::fs::write(
        &vis,
        json!({"principals": {"eval-agent": ["fixtures/alpha"]}}).to_string(),
    )
    .unwrap();
    let auth = format!("Bearer {TOKEN}");
    for restricted in [false, true] {
        let mut c = Command::new(env!("CARGO_BIN_EXE_lanternfish-server"));
        c.args([
            "serve",
            "--listen",
            "127.0.0.1:0",
            "--arm",
            "search",
            "--manifest",
        ])
        .arg(&m)
        .arg("--index")
        .arg(f.root.join("idx"))
        .arg("--tokens")
        .arg(&tokens);
        if restricted {
            c.arg("--visibility").arg(&vis);
        }
        let mut child = c
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let addr = line
            .trim()
            .strip_prefix("listening on http://")
            .unwrap()
            .to_string();
        let (status, body) = request(
            &addr,
            "GET",
            "/v1/identity",
            &[("Authorization", &auth)],
            b"",
        );
        let _ = child.kill();
        let _ = child.wait();
        let v: Value = serde_json::from_slice(&body).unwrap();
        if restricted {
            assert_eq!(status, 404);
            assert_eq!(v["error"]["code"], "identity_unavailable");
            continue;
        }
        assert_eq!(status, 200, "{v}");
        assert_eq!(v["manifest_sha256"], sha256_file(&m).unwrap().as_str());
        assert_eq!(v["catalog_refs_digest"], catalog_digest().as_str());
        assert!(
            v["build"]["binary_sha256"]
                .as_str()
                .is_some_and(|s| s.len() == 64),
            "{v}"
        );
        // The MCP SDK, as the lockfile pins it (an eval run records it).
        assert_eq!(
            v["build"]["mcp_sdk"],
            json!({"name": "rmcp", "version": locked_version("rmcp")}),
            "{v}"
        );
        assert_no_names(&v);
    }
}

/// The version `Cargo.lock` pins for `krate`.
fn locked_version(krate: &str) -> String {
    let lock = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.lock");
    let lock = std::fs::read_to_string(lock).unwrap();
    let mut lines = lock.lines();
    while let Some(l) = lines.next() {
        if l == format!("name = \"{krate}\"") {
            let v = lines.next().unwrap();
            return v
                .strip_prefix("version = \"")
                .and_then(|v| v.strip_suffix('"'))
                .unwrap()
                .to_string();
        }
    }
    panic!("{krate} not in Cargo.lock");
}
