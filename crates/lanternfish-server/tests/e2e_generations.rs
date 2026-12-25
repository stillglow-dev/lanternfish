//! End to end with the binary (design `serving-incremental.md` §5.3):
//! `serve` an index with `CURRENT` (no `--manifest`: the generation carries
//! its own), update the index from this process underneath it, and observe
//! the new generation, through `--watch-current` polling and through
//! `SIGHUP`. An old snapshot token keeps answering from its generation
//! (without the content the update added) and pins it against a
//! compaction's GC; a failed refresh keeps the old generation and turns
//! `/healthz` to 503 until a good one. Localhost only.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use lanternfish_core::{Engine, Manifest, fixtures};
use lanternfish_index::SpikeEngine;
use lanternfish_server::principal::token_hash_hex;
use serde_json::{Value, json};

const TOKEN: &str = "tok-gen-0123456789";
const MAIN_GO: &str = "refs/heads/main:src/main.go";
const APP_YAML: &str = "refs/heads/main:config/app.yaml";
const V09: &str = "version: \"0.9\"";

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

fn spawn(dir: &Path, idx: &Path, extra: &[&str]) -> Server {
    let tokens = dir.join("tokens.json");
    let t = json!({"tokens": [
        {"blake3": token_hash_hex(TOKEN), "principal": {"id": "gen", "display": "gen@example.test"}},
    ]});
    std::fs::write(&tokens, t.to_string()).unwrap();
    std::fs::set_permissions(&tokens, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_lanternfish-server"))
        .args(["serve", "--listen", "127.0.0.1:0"])
        .arg("--index")
        .arg(idx)
        .arg("--tokens")
        .arg(&tokens)
        .args(extra)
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

/// One HTTP/1.1 request; `(status, body)`.
fn request(addr: &str, method: &str, path: &str, auth: bool, body: &[u8]) -> (u16, Vec<u8>) {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    if auth {
        req.push_str(&format!("Authorization: Bearer {TOKEN}\r\n"));
        req.push_str("Content-Type: application/json\r\n");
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
        let mut out = Vec::new();
        let mut b = &body[..];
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

fn healthz(addr: &str) -> (u16, String) {
    let (st, b) = request(addr, "GET", "/healthz", false, b"");
    (st, String::from_utf8(b).unwrap())
}

/// `(ref:path rows, snapshot token)` of an exhaustive search on alpha's
/// `main`, optionally under `tok`.
fn on_main(addr: &str, query: &str, tok: Option<&str>) -> (Vec<String>, String) {
    let mut a = json!({"query": query, "scope": {"repos": ["fixtures/alpha"]},
                       "refs": ["refs/heads/main"], "k": null});
    if let Some(t) = tok {
        a["snapshot"] = json!(t);
    }
    let (st, body) = request(
        addr,
        "POST",
        "/v1/tools/search_code",
        true,
        a.to_string().as_bytes(),
    );
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["complete"], true, "{v}");
    let rows = v["results"]
        .as_array()
        .unwrap_or_else(|| panic!("{v}"))
        .iter()
        .map(|r| {
            format!(
                "{}:{}",
                r["ref"].as_str().unwrap(),
                r["path"].as_str().unwrap()
            )
        })
        .collect();
    (rows, v["snapshot"].as_str().unwrap().to_string())
}

/// Poll `f` (100 ms apart) until it holds, for at most 30 s.
fn until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

// kill(2), declared here: this crate does not depend on `libc`, and std
// already links the C library on unix. `pid_t` and `int` are i32 on Linux
// and macOS, and SIGHUP is 1 on both. No `kill` binary from PATH (TM-G9;
// the slim Linux builder has none).
#[allow(unsafe_code)]
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}
const SIGHUP: i32 = 1;

/// SIGHUP the server child; panics, with the OS error, when it cannot.
fn hup(s: &Server) {
    let pid = i32::try_from(s.child.id()).expect("child pid fits pid_t");
    // kill(0) or kill(1) would signal the caller's group or init.
    assert!(pid > 1, "refusing to signal pid {pid}");
    // SAFETY: kill(2) takes plain integers and touches no memory; the
    // target is a range-checked pid (> 1) of a child this test spawned.
    #[allow(unsafe_code)]
    let r = unsafe { kill(pid, SIGHUP) };
    let err = std::io::Error::last_os_error();
    assert_eq!(r, 0, "kill({pid}, SIGHUP) failed: {err}");
}

fn main_at(m: &Manifest, from: &str) -> Manifest {
    let mut m = m.clone();
    let alpha = m
        .repos
        .iter_mut()
        .find(|r| r.repo_id == "fixtures/alpha")
        .unwrap();
    let src = alpha.refs.iter().find(|r| r.name == from).unwrap().clone();
    let main = alpha
        .refs
        .iter_mut()
        .find(|r| r.name == "refs/heads/main")
        .unwrap();
    main.commit = src.commit;
    main.root_tree = src.root_tree;
    m
}

struct Fx {
    tmp: tempfile::TempDir,
    /// alpha main at C1 (no healthHandler, version "0.9").
    m1: Manifest,
    /// The fixtures as built (main has healthHandler).
    m2: Manifest,
}

fn fixture() -> Fx {
    let tmp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let m2 = fixtures::build(&tmp.path().join("fixtures")).unwrap();
    let m1 = main_at(&m2, "refs/tags/v0.9");
    Fx { tmp, m1, m2 }
}

fn index(fx: &Fx, name: &str) -> std::path::PathBuf {
    let idx = fx.tmp.path().join(name);
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2().index(&fx.m1, &idx).unwrap();
    idx
}

#[test]
fn watch_current_serves_updates_and_old_tokens_keep_their_generation() {
    let fx = fixture();
    let idx = index(&fx, "watched");
    let s = spawn(fx.tmp.path(), &idx, &["--watch-current", "1"]);
    assert_eq!(healthz(&s.addr), (200, "ok".to_string()));
    let (rows, t0) = on_main(&s.addr, "healthHandler", None);
    assert!(rows.is_empty(), "{rows:?}");

    // An update from this process while the server runs.
    let mut e = SpikeEngine::legacy_d2();
    e.update(&fx.m2, &idx).unwrap();
    until("the update to be served", || {
        on_main(&s.addr, "healthHandler", None).0 == [MAIN_GO]
    });
    // The old token answers from generation 0.
    assert!(on_main(&s.addr, "healthHandler", Some(&t0)).0.is_empty());
    assert_eq!(on_main(&s.addr, V09, Some(&t0)).0, vec![APP_YAML]);

    // A compaction: the in-place base generation 0 used is pinned by the
    // server (t0's lease), so GC must leave it.
    let st = e.compact(&fx.m2, &idx).unwrap();
    assert!(
        st.extra["segments_pinned"].as_u64().unwrap() >= 1,
        "{:?}",
        st.extra
    );
    assert!(idx.join("lanternfish.idx").exists());
    assert_eq!(on_main(&s.addr, V09, Some(&t0)).0, vec![APP_YAML]);
    assert_eq!(on_main(&s.addr, "healthHandler", None).0, vec![MAIN_GO]);
    assert_eq!(healthz(&s.addr), (200, "ok".to_string()));
}

#[test]
fn sighup_refreshes_and_a_failed_refresh_keeps_the_old_generation() {
    let fx = fixture();
    let idx = index(&fx, "hup");
    let s = spawn(fx.tmp.path(), &idx, &[]);
    let (rows, t0) = on_main(&s.addr, "healthHandler", None);
    assert!(rows.is_empty());

    // Without --watch-current nothing changes until SIGHUP.
    let mut e = SpikeEngine::legacy_d2();
    e.update(&fx.m2, &idx).unwrap();
    assert!(on_main(&s.addr, "healthHandler", None).0.is_empty());
    hup(&s);
    until("SIGHUP to publish the update", || {
        on_main(&s.addr, "healthHandler", None).0 == [MAIN_GO]
    });

    // A corrupt manifest copy: the refresh fails, the server keeps
    // generation 1 and says so on /healthz.
    e.update(&fx.m1, &idx).unwrap();
    let rec = lanternfish_index::snapshot::read_record(&idx)
        .unwrap()
        .unwrap();
    let copy = idx.join(&rec.manifest.unwrap().path);
    let good = std::fs::read(&copy).unwrap();
    let mut bad = good.clone();
    let i = bad.len() / 2;
    bad[i] ^= 0x20;
    std::fs::write(&copy, &bad).unwrap();
    hup(&s);
    until("/healthz to report the failed refresh", || {
        healthz(&s.addr) == (503, "refresh_failing".to_string())
    });
    assert_eq!(on_main(&s.addr, "healthHandler", None).0, vec![MAIN_GO]);
    assert!(on_main(&s.addr, "healthHandler", Some(&t0)).0.is_empty());

    // Repaired: the next SIGHUP publishes it and clears /healthz.
    std::fs::write(&copy, &good).unwrap();
    hup(&s);
    until("the repaired generation", || {
        on_main(&s.addr, "healthHandler", None).0.is_empty()
            && healthz(&s.addr) == (200, "ok".to_string())
    });
    assert_eq!(on_main(&s.addr, V09, None).0, vec![APP_YAML]);
}

#[test]
fn watch_current_is_refused_without_current() {
    let fx = fixture();
    let idx = index(&fx, "legacy");
    std::fs::remove_file(idx.join("CURRENT")).unwrap();
    std::fs::remove_dir_all(idx.join("manifests")).unwrap();
    let tokens = fx.tmp.path().join("t.json");
    std::fs::write(&tokens, r#"{"tokens": []}"#).unwrap();
    std::fs::set_permissions(&tokens, std::fs::Permissions::from_mode(0o600)).unwrap();
    let m = fx.tmp.path().join("fixtures/fixtures.manifest.json");
    let out = Command::new(env!("CARGO_BIN_EXE_lanternfish-server"))
        .args(["serve", "--listen", "127.0.0.1:0", "--watch-current", "1"])
        .arg("--index")
        .arg(&idx)
        .arg("--tokens")
        .arg(&tokens)
        .arg("--manifest")
        .arg(&m)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("has no CURRENT"), "{err}");
}
