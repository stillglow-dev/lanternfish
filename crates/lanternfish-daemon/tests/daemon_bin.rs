//! The `lanternfish-daemon` binary end to end, offline (design `e2e.md`
//! §11 slice 1): `check-config`, the serve role over a fixture index with
//! synced visibility read from the SCM store, the operator listener and its
//! token, JSON logs that never carry a token, and SIGTERM shutdown.

// For `send_sigterm` only; this file keeps its own copies of the rest.
mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lanternfish_core::{Engine, fixtures};
use lanternfish_daemon::deps_build::LOCK_MARK;
use lanternfish_index::SpikeEngine;
use lanternfish_scm::caps::{HostCaps, HostKind};
use lanternfish_scm::fetch::{MARKER, mirror_dir};
use lanternfish_scm::guard::{GuardConfig, GuardMode, SweepObservation, assess};
use lanternfish_scm::model::{
    AclUnit, Grant, Granularity, HostId, HostRepoId, IdentityId, PermSnapshot, RepoKey, RepoMeta,
    SnapshotScope, Subject, UnixMillis, Visibility,
};
use lanternfish_scm::store::{HostRecord, Store};
use serde_json::{Value, json};

const ALICE: &str = "alice-token-0b7e5f";
const BOB: &str = "bob-token-91c2aa";
const OPS: &str = "ops-token-55d1e0-0123456789abcdef01";

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_lanternfish-daemon")
}

fn private_file(p: &Path, body: &str) {
    std::fs::write(p, body).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)).unwrap();
}

fn hash(t: &str) -> String {
    blake3::hash(t.as_bytes()).to_hex().to_string()
}

fn key(h: &str, n: &str) -> RepoKey {
    RepoKey::new(HostId::new(h).unwrap(), HostRepoId::new(n).unwrap())
}

/// One HTTP/1.1 request; `(status, body)`.
fn request(
    addr: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: &[u8],
) -> (u16, Vec<u8>) {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    if let Some(t) = token {
        req.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    req.push_str("Content-Type: application/json\r\n");
    req.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    send(&mut s, &req, body);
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

/// Send a request in one write: a server that refuses by the head alone may
/// close before a second one arrives, and that resets the connection.
fn send(to: &mut impl Write, head: &str, body: &[u8]) {
    to.write_all(&[head.as_bytes(), body].concat()).unwrap();
}

#[test]
fn a_request_is_sent_in_one_write() {
    struct Writes(Vec<Vec<u8>>);
    impl Write for Writes {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.push(bytes.to_vec());
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writes = Writes(Vec::new());
    send(&mut writes, "the head\r\n\r\n", b"the body");
    assert_eq!(writes.0, [b"the head\r\n\r\nthe body"]);
}

/// A bodiless GET's whole response, minus the `Date` line (which varies
/// by the second): status line, headers and body, byte for byte.
fn raw_get(addr: &str, path: &str, token: Option<&str>) -> String {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let mut req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    if let Some(t) = token {
        req.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).unwrap();
    String::from_utf8_lossy(&raw)
        .split("\r\n")
        .filter(|l| !l.to_ascii_lowercase().starts_with("date:"))
        .collect::<Vec<_>>()
        .join("\r\n")
}

fn tool(addr: &str, token: &str, name: &str, args: Value) -> (u16, Value) {
    let (st, b) = request(
        addr,
        "POST",
        &format!("/v1/tools/{name}"),
        Some(token),
        args.to_string().as_bytes(),
    );
    (st, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

struct Daemon {
    child: Child,
    log: Arc<Mutex<String>>,
    query: String,
    ops: String,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start(config: &Path) -> Daemon {
    // The sync role's config apply (review M3: a serve-only process does
    // not write the config's links and grants).
    {
        let cfg = lanternfish_daemon::config::Config::load(config).unwrap();
        let mut st = Store::open(&cfg.store_path()).unwrap();
        lanternfish_daemon::identity::apply(
            &mut st,
            &cfg,
            &lanternfish_daemon::identity::NoResolver,
            UnixMillis::now(),
        )
        .unwrap();
    }
    // The daemon refuses a data_dir others can read (TM-G7); the fixture
    // world built it with create_dir_all (0755).
    let text = std::fs::read_to_string(config).unwrap();
    if let Some(p) = text
        .lines()
        .find(|l| l.starts_with("data_dir"))
        .and_then(|l| l.split('"').nth(1))
        .filter(|p| Path::new(p).is_dir())
    {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut child = Command::new(bin())
        .args(["run", "--config"])
        .arg(config)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let log = Arc::new(Mutex::new(String::new()));
    let (tx, rx) = std::sync::mpsc::channel::<(String, String)>();
    let err = child.stderr.take().unwrap();
    let sink = log.clone();
    std::thread::spawn(move || {
        for line in BufReader::new(err).lines() {
            let Ok(line) = line else { break };
            if let Ok(v) = serde_json::from_str::<Value>(&line)
                && v["event"] == "listening"
            {
                let _ = tx.send((
                    v["listener"].as_str().unwrap_or("").to_string(),
                    v["addr"].as_str().unwrap_or("").to_string(),
                ));
            }
            let mut l = sink.lock().unwrap();
            l.push_str(&line);
            l.push('\n');
        }
    });
    let (mut query, mut ops) = (String::new(), String::new());
    let deadline = Instant::now() + Duration::from_secs(60);
    while query.is_empty() || ops.is_empty() {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok((which, addr)) if which == "query" => query = addr,
            Ok((_, addr)) => ops = addr,
            Err(_) => panic!("daemon did not start:\n{}", log.lock().unwrap()),
        }
    }
    Daemon {
        child,
        log,
        query,
        ops,
    }
}

#[test]
fn serve_role_end_to_end() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let data = dir.path().join("data");
    let mut m = fixtures::build(&dir.path().join("fixtures")).unwrap();

    // Mirrors at their key paths (E3); alpha and alpha-fork stay unbound.
    let edge = key("local", "file:///srv/git/edge.git");
    let vendorer = key("gitea-e2e", "vendorer");
    for r in &mut m.repos {
        let k = match r.repo_id.as_str() {
            "fixtures/edge" => edge.clone(),
            "fixtures/vendorer" => vendorer.clone(),
            _ => continue,
        };
        let dest = mirror_dir(&data.join("mirrors"), &k);
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::rename(&r.mirror_path, &dest).unwrap();
        std::fs::write(
            dest.join(MARKER),
            json!({"repo_key": k.encode()}).to_string(),
        )
        .unwrap();
        r.mirror_path = dest;
    }
    let idx = data.join("index");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2().index(&m, &idx).unwrap();

    // The store as the sync role would leave it.
    {
        let mut st = Store::open(&lanternfish_scm::store::default_path(&data)).unwrap();
        let now = UnixMillis::now();
        for (h, k) in [
            ("local", HostKind::PlainGit),
            ("gitea-e2e", HostKind::Gitea),
        ] {
            st.upsert_host(
                &HostRecord {
                    id: HostId::new(h).unwrap(),
                    base_url: "https://127.0.0.1:18443".into(),
                    caps: HostCaps::defaults(k),
                    guard_mode: GuardMode::FailClosed,
                },
                now,
            )
            .unwrap();
            let sw = st
                .begin_sweep(&HostId::new(h).unwrap(), "sync", "repo", now)
                .unwrap();
            st.finish_sweep(sw, 1, now).unwrap();
        }
        let ok = assess(
            &GuardConfig::default(),
            &SweepObservation {
                covered: 2,
                ..Default::default()
            },
        );
        // The store's default branch is the served one (the index role
        // builds the generation from it; a difference is a moved default,
        // index-lag port A4).
        for (k, id, default, grants) in [
            (&edge, "fixtures/edge", "refs/heads/main", vec![]),
            (
                &vendorer,
                "fixtures/vendorer",
                "refs/heads/trunk",
                vec![Grant {
                    subject: Subject::Account("7".into()),
                    unit: AclUnit::Repo {
                        repo: vendorer.clone(),
                    },
                    level: None,
                    evidence_as_of: None,
                }],
            ),
        ] {
            st.upsert_repo(
                &RepoMeta {
                    key: k.clone(),
                    repo_id: id.into(),
                    clone_url: "https://127.0.0.1:18443/x.git".into(),
                    default_branch: Some(default.into()),
                    visibility: Visibility::Private,
                    archived: false,
                    disabled: false,
                    fork_of: None,
                    repository_access_private: false,
                    guest_audience: Default::default(),
                    etag: None,
                    updated_at: None,
                },
                now,
            )
            .unwrap();
            st.commit_perm_snapshot(
                &PermSnapshot {
                    scope: SnapshotScope::Repo { repo: k.clone() },
                    as_of: now,
                    granularity: Granularity::Repo,
                    grants,
                    visibility: None,
                    complete: true,
                    lossy: vec![],
                    identity: IdentityId("sync".into()),
                },
                &ok,
                None,
                now,
            )
            .unwrap();
            // The sync role has fetched it: its tips are the served
            // commits and its last check succeeded. (A bound repo the
            // store never checked and holds no tip of is not served as
            // complete: third leak review, follow-up LOW 1.)
            let entry = m.repos.iter().find(|r| r.repo_id == id).unwrap();
            for r in &entry.refs {
                st.commit_ref_changes(
                    k,
                    &lanternfish_scm::store::RefBatch {
                        cause: lanternfish_scm::model::ChangeCause::Poll,
                        observed_at: now,
                        mirror: data.join("mirrors"),
                        updates: vec![lanternfish_scm::store::TipUpdate {
                            name: r.name.clone(),
                            expected_old: None,
                            new: Some(
                                lanternfish_scm::model::RefTip::new(
                                    r.name.as_str(),
                                    lanternfish_scm::model::Oid::new(r.commit.clone()).unwrap(),
                                    None,
                                )
                                .unwrap(),
                            ),
                            reason: None,
                        }],
                    },
                )
                .unwrap();
            }
            st.put_schedule(&lanternfish_scm::store::ScheduleRow {
                repo: k.clone(),
                tier: lanternfish_scm::cost::Tier::WarmCold,
                next_due: now,
                interval_s: 60.0,
                lambda: 0.0,
                last_poll_at: Some(now),
                last_change_at: None,
                hinted_at: None,
                consecutive_failures: 0,
                last_error: None,
                hook_trusted: false,
                confirmed_at: None,
            })
            .unwrap();
        }
        // alice's Gitea user sync has run (an unprobed linked account is
        // disclosed as incomplete).
        st.commit_perm_snapshot(
            &PermSnapshot {
                scope: SnapshotScope::User {
                    account: lanternfish_scm::model::HostAccount {
                        host: HostId::new("gitea-e2e").unwrap(),
                        account: "7".into(),
                    },
                },
                as_of: now,
                granularity: Granularity::Repo,
                grants: vec![],
                visibility: None,
                complete: true,
                lossy: vec![],
                identity: IdentityId("sync".into()),
            },
            &ok,
            None,
            now,
        )
        .unwrap();
    }

    let tokens = dir.path().join("tokens.json");
    private_file(
        &tokens,
        &json!({"tokens": [
            {"blake3": hash(ALICE), "principal": {"id": "alice", "display": "alice@example.test"}},
            {"blake3": hash(BOB), "principal": {"id": "bob", "display": "bob@example.test"}},
        ]})
        .to_string(),
    );
    let ops_token = dir.path().join("ops.token");
    private_file(&ops_token, &format!("{OPS}\n"));
    let config = dir.path().join("lanternfish.toml");
    std::fs::write(
        &config,
        format!(
            r#"
data_dir = "{data}"
roles = ["serve"]

[serve]
listen = "127.0.0.1:0"

[ops]
listen = "127.0.0.1:0"
token = "file:{ops}"

[auth]
mode = "static"
static_tokens = "{tokens}"

[[host]]
id = "gitea-e2e"
kind = "gitea"
base_url = "https://127.0.0.1:18443"

[[host]]
id = "local"
kind = "plain_git"
base_url = "file:///srv/git"

[[principal]]
id = "alice"
links = {{ gitea-e2e = {{ id = "7" }} }}

[[principal]]
id = "bob"

[[grant]]
host = "local"
repo = "file:///srv/git/edge.git"
principals = ["alice"]
"#,
            data = data.display(),
            ops = ops_token.display(),
            tokens = tokens.display(),
        ),
    )
    .unwrap();

    // check-config: ok, and a refusal exits non-zero. The fixture world
    // built data_dir 0755; the daemon wants 0700 (TM-G7).
    std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
    let out = Command::new(bin())
        .args(["check-config", "--config"])
        .arg(&config)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok");
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains("content_verify"),
        "the default needs no note"
    );
    // Review LOW 5 (lane index-robust): turning content checks off is
    // accepted, with a note saying what it gives up.
    let off = dir.path().join("off.toml");
    std::fs::write(
        &off,
        std::fs::read_to_string(&config).unwrap() + "\n[index]\ncontent_verify = \"off\"\n",
    )
    .unwrap();
    let out = Command::new(bin())
        .args(["check-config", "--config"])
        .arg(&off)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(
        err.contains("note: index.content_verify = \"off\""),
        "no off note: {err}"
    );
    let bad = dir.path().join("bad.toml");
    std::fs::write(
        &bad,
        std::fs::read_to_string(&config)
            .unwrap()
            .replace("roles", "rolez"),
    )
    .unwrap();
    let out = Command::new(bin())
        .args(["check-config", "--config"])
        .arg(&bad)
        .output()
        .unwrap();
    assert!(!out.status.success());
    // The sync role on a host it cannot sync (here: a Gitea host with no
    // sync identity) is refused at start, not skipped.
    let all_roles = dir.path().join("roles.toml");
    std::fs::write(
        &all_roles,
        std::fs::read_to_string(&config)
            .unwrap()
            .replace("roles = [\"serve\"]", "roles = [\"sync\", \"serve\"]"),
    )
    .unwrap();
    let out = Command::new(bin())
        .args(["run", "--config"])
        .arg(&all_roles)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("sync_identity is required"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let d = start(&config);

    // alice: the explicit grant (edge) and her account grant (vendorer).
    let (st, edge_refs) = tool(
        &d.query,
        ALICE,
        "list_refs",
        json!({"repo": "fixtures/edge"}),
    );
    assert_eq!(st, 200, "{edge_refs}");
    assert_eq!(edge_refs["perm_source"], "synced");
    let (st, _) = tool(
        &d.query,
        ALICE,
        "list_refs",
        json!({"repo": "fixtures/vendorer"}),
    );
    assert_eq!(st, 200);
    // Unbound repos are invisible to everyone; bob sees nothing.
    let (st_alpha, alpha) = tool(
        &d.query,
        ALICE,
        "list_refs",
        json!({"repo": "fixtures/alpha"}),
    );
    let (st_nope, nope) = tool(
        &d.query,
        ALICE,
        "list_refs",
        json!({"repo": "fixtures/nope"}),
    );
    assert_eq!(
        (st_alpha, &alpha["error"]["code"]),
        (st_nope, &nope["error"]["code"])
    );
    let (st_bob, bob) = tool(&d.query, BOB, "list_refs", json!({"repo": "fixtures/edge"}));
    assert_eq!(st_bob, st_nope, "{bob}");
    let (_, s) = tool(&d.query, BOB, "search_code", json!({"query": "func"}));
    assert_eq!(s["complete"], false, "{s}");
    let (_, a) = tool(&d.query, ALICE, "search_code", json!({"query": "func"}));
    assert_eq!(a["complete"], true, "{a}");
    let skipped = s["skipped"].as_array().unwrap();
    assert!(
        skipped.iter().any(|x| x["reason"] == "perm_stale"
            && x["suggested"]["hint"] == "host gitea-e2e: not linked to an account on this host"),
        "{s}"
    );
    // No body: the 401 is sent before a body is read, and closing a
    // socket with unread input resets it, which can race the response
    // (a listener interop gap noted in TM G2).
    let (st, _) = request(
        &d.query,
        "POST",
        "/v1/tools/list_refs",
        Some("garbage"),
        b"",
    );
    assert_eq!(st, 401);

    // Static tokens: no authorization server to advertise. The challenge
    // stays plain `Bearer`, and the RFC 9728 paths answer exactly as any
    // unknown path, with no token, a refused one and a valid one.
    let refused = raw_get(&d.query, "/v1/identity", Some("garbage"));
    assert!(refused.starts_with("HTTP/1.1 401"), "{refused}");
    assert!(
        refused
            .to_ascii_lowercase()
            .contains("\r\nwww-authenticate: bearer\r\n"),
        "{refused}"
    );
    for tok in [None, Some("garbage"), Some(ALICE)] {
        let unknown = raw_get(&d.query, "/no-such-path-7f3a", tok);
        for path in [
            "/.well-known/oauth-protected-resource",
            "/.well-known/oauth-protected-resource/mcp",
        ] {
            assert_eq!(raw_get(&d.query, path, tok), unknown, "{path} {tok:?}");
        }
    }

    // Operator listener: health is open, the rest needs the token.
    let (st, b) = request(&d.ops, "GET", "/healthz", None, b"");
    assert_eq!((st, b.as_slice()), (200, b"ok".as_slice()));
    assert_eq!(request(&d.ops, "GET", "/readyz", None, b"").0, 401);
    assert_eq!(request(&d.ops, "GET", "/metrics", Some(ALICE), b"").0, 401);
    let (st, b) = request(&d.ops, "GET", "/readyz", Some(OPS), b"");
    assert_eq!(st, 200);
    let r: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(r["ready"], true);
    assert_eq!(r["perms"]["store_ok"], true);
    assert_eq!(r.get("commit_graph"), Some(&Value::Null));
    let (st, b) = request(&d.ops, "GET", "/metrics", Some(OPS), b"");
    assert_eq!(st, 200);
    let metrics = String::from_utf8(b).unwrap();
    assert!(metrics.contains("\nlf_index_generation "), "{metrics}");
    assert!(
        metrics.contains("lf_perm_unbound_repos_total 2"),
        "{metrics}"
    );
    // Per-tool calls (`lf_tool_*`): fixed labels only, the refused-token
    // call above not among them, no principal, repo or query.
    for series in [
        "lf_tool_calls_total{tool=\"list_refs\",transport=\"http\",outcome=\"unknown_repo\"} ",
        "lf_tool_calls_total{tool=\"search_code\",transport=\"http\",outcome=\"ok\"} ",
        "lf_tool_incomplete_total{tool=\"search_code\",reason=\"skipped\"} ",
        "lf_tool_call_duration_seconds_count{tool=\"list_refs\"} ",
    ] {
        assert!(metrics.contains(series), "{series}: {metrics}");
    }
    for leak in ["alice", "bob", "fixtures/", "func", "garbage"] {
        assert!(!metrics.contains(leak), "{leak}: {metrics}");
    }
    // R68: the store's outbox, two store-wide series with no label, on the
    // operator listener only (the query listener: below). Nothing a newer
    // release wrote is in this store, so nothing is held.
    let outbox: Vec<&str> = metrics
        .lines()
        .filter(|l| l.starts_with("lf_outbox_"))
        .collect();
    assert_eq!(outbox.len(), 2, "{metrics}");
    for (l, name) in outbox.iter().zip(["lf_outbox_pending ", "lf_outbox_held "]) {
        let v = l.strip_prefix(name).unwrap_or_else(|| panic!("{l}"));
        v.parse::<u64>().unwrap_or_else(|_| panic!("{l}"));
    }
    assert_eq!(outbox[1], "lf_outbox_held 0", "{metrics}");
    // Refused bearer tokens (static mode, D54): one fixed series. Three
    // presented tokens that match no entry add three; a valid token, no
    // header and a non-bearer scheme add nothing. No part of a token is
    // in the output.
    const REFUSED: &str = "lf_auth_failures_total{mode=\"static\",reason=\"unknown_token\"} ";
    let refused_count = |m: &str| -> u64 {
        m.lines()
            .find_map(|l| l.strip_prefix(REFUSED))
            .unwrap_or_else(|| panic!("{REFUSED}: {m}"))
            .parse()
            .unwrap()
    };
    let before = refused_count(&metrics);
    assert!(before >= 1, "{metrics}");
    for t in ["secret-one-9d1f", "secret-two-9d1f", "secret-three-9d1f"] {
        assert_eq!(
            request(&d.query, "POST", "/v1/tools/list_refs", Some(t), b"").0,
            401
        );
    }
    assert_eq!(request(&d.query, "GET", "/v1/identity", None, b"").0, 401);
    assert_ne!(
        request(&d.query, "POST", "/v1/tools/list_refs", Some(ALICE), b"{}").0,
        401
    );
    let (_, b) = request(&d.ops, "GET", "/metrics", Some(OPS), b"");
    let after = String::from_utf8(b).unwrap();
    assert_eq!(refused_count(&after), before + 3, "{after}");
    assert!(!after.contains("secret-"), "{after}");
    assert_eq!(
        after
            .lines()
            .filter(|l| l.starts_with("lf_auth_failures_total"))
            .count(),
        1,
        "{after}"
    );
    // The query listener does not serve operator endpoints (so no
    // `lf_outbox_*` either, R68).
    let (st, b) = request(&d.query, "GET", "/metrics", Some(ALICE), b"");
    assert_ne!(st, 200);
    assert!(!String::from_utf8_lossy(&b).contains("lf_"));

    // SIGTERM: a clean exit.
    common::send_sigterm(&d.child);
    let mut d = d;
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(s) = d.child.try_wait().unwrap() {
            break s;
        }
        assert!(Instant::now() < deadline, "no exit after SIGTERM");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "{status:?}");
    std::thread::sleep(Duration::from_millis(100));

    // Logs: JSON lines, and never a token (raw or hashed).
    let log = d.log.lock().unwrap().clone();
    for line in log.lines() {
        let v: Value = serde_json::from_str(line).unwrap_or_else(|_| panic!("not JSON: {line}"));
        assert!(v["ts"].is_string() && v["level"].is_string() && v["event"].is_string());
    }
    // A serve-only process never writes the config's links and grants
    // (review M3): the harness applied them, as a sync process would.
    assert!(!log.contains("\"event\":\"identity_applied\""), "{log}");
    assert!(log.contains("\"event\":\"shutdown\""), "{log}");
    for secret in [ALICE, BOB, OPS, &hash(ALICE), &hash(OPS)] {
        assert!(!log.contains(secret), "a token reached the log");
    }
}

/// D81: the daemon has no budget-profile flag on any subcommand that
/// serves or checks a config; `eval` is `lanternfish-server serve` only.
/// The config key is refused by
/// `config::parse_error_tests::d81_a_budget_profile_is_refused`.
#[test]
fn d81_no_budget_profile_flag() {
    for sub in ["run", "check-config"] {
        let out = Command::new(bin())
            .args([
                sub,
                "--config",
                "/nonexistent.toml",
                "--budget-profile",
                "eval",
            ])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(!out.status.success(), "{sub}");
        let e = String::from_utf8_lossy(&out.stderr);
        assert!(
            e.contains("unexpected argument '--budget-profile'"),
            "{sub}: {e}"
        );
    }
}

/// R124 slice 2: the `principal` flags of the host check parse (each run
/// stops on the missing config, not on a usage error), and `--filter`
/// belongs to the member listing only.
#[test]
fn principal_host_check_flags_parse() {
    let run = |args: &[&str]| {
        let out = Command::new(bin())
            .arg("principal")
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(!out.status.success(), "{args:?}");
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let c = ["--config", "/nonexistent.toml"];
    for args in [
        &[
            "add",
            c[0],
            c[1],
            "jane",
            "--gitlab-login",
            "jdoe",
            "--yes",
            "--expect-id",
            "17",
        ][..],
        &[
            "add",
            c[0],
            c[1],
            "jane",
            "--login",
            "gitlab=jdoe",
            "--login",
            "gt=sam",
        ],
        &["add", c[0], c[1], "jane", "--link", "gitlab=17"],
        &["lookup", c[0], c[1], "gitlab", "jdoe"],
        &[
            "lookup",
            c[0],
            c[1],
            "bbc",
            "--workspace",
            "acme",
            "--filter",
            "j",
        ],
    ] {
        let e = run(args);
        assert!(e.contains("reading config"), "{args:?}: {e}");
    }
    for args in [
        &["lookup", c[0], c[1], "gitlab", "jdoe", "--filter", "x"][..],
        &[
            "lookup",
            c[0],
            c[1],
            "gitlab",
            "jdoe",
            "--workspace",
            "acme",
        ],
        &["lookup", c[0], c[1], "gitlab"],
    ] {
        let e = run(args);
        assert!(!e.contains("reading config"), "{args:?}: {e}");
    }
}

/// R124 operator UX P1: the `principal` CLI's JSON log lines never
/// interleave with the operator's text on stderr: they come after it, and
/// stdout still carries the token line only.
#[test]
fn principal_log_lines_follow_the_operator_text() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    std::fs::write(dir.join("enroll.key"), [5u8; 32]).unwrap();
    std::fs::set_permissions(
        dir.join("enroll.key"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    private_file(&dir.join("tokens.json"), r#"{"tokens":[]}"#);
    private_file(&dir.join("gl.token"), "glpat-fixture\n");
    let trial = lanternfish_daemon::config::ms_date(UnixMillis::now().0 + 30 * 86_400_000);
    let cfg = dir.join("lanternfish.toml");
    std::fs::write(
        &cfg,
        format!(
            r#"
data_dir = "{data}"
roles = ["serve"]
[serve]
listen = "127.0.0.1:0"
[auth]
mode = "static"
static_tokens = "{dir}/tokens.json"
enrollment_key = "file:{dir}/enroll.key"
trial_ends = "{trial}"

[[host]]
id = "gitlab"
kind = "gitlab"
base_url = "https://gitlab.example.test"
[host.sync_identity]
cred_kind = "pat"
secret = "file:{dir}/gl.token"
scopes = ["read_api", "sudo", "read_repository"]
"#,
            data = dir.join("data").display(),
            dir = dir.display(),
        ),
    )
    .unwrap();
    let c = lanternfish_daemon::config::Config::load(&cfg).unwrap();
    let mut st = Store::open(&c.store_path()).unwrap();
    st.upsert_host(
        &HostRecord {
            id: HostId::new("gitlab").unwrap(),
            base_url: "https://gitlab.example.test".into(),
            caps: HostCaps::defaults(HostKind::GitLab),
            guard_mode: GuardMode::FailClosed,
        },
        UnixMillis(1),
    )
    .unwrap();
    drop(st);
    let run = |args: &[&str]| {
        let out = Command::new(bin())
            .arg("principal")
            .args(args)
            .arg("--config")
            .arg(&cfg)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    for args in [
        &["add", "jane", "--link", "gitlab=17", "--no-host-check"][..],
        &["revoke", "jane"],
    ] {
        let (ok, out, err) = run(args);
        assert!(ok, "{args:?}: {err}");
        let lines: Vec<&str> = err.lines().collect();
        let json: Vec<usize> = (0..lines.len())
            .filter(|i| lines[*i].starts_with('{'))
            .collect();
        let text: Vec<usize> = (0..lines.len())
            .filter(|i| !lines[*i].starts_with('{'))
            .collect();
        assert!(!json.is_empty() && !text.is_empty(), "{args:?}: {err}");
        assert!(
            json.iter().min() > text.iter().max(),
            "{args:?}: log lines after the operator's text:\n{err}"
        );
        assert!(!out.contains('{'), "{args:?}: {out}");
    }
}

/// A config with the index and the serve role and no host: its first index
/// run publishes a generation of no repositories.
fn deps_config(root: &Path, serve: &str, deps: &str) -> std::path::PathBuf {
    let tokens = root.join("tokens.json");
    private_file(&tokens, r#"{"tokens": []}"#);
    let config = root.join("lanternfish.toml");
    std::fs::write(
        &config,
        format!(
            r#"
data_dir = "{data}"
roles = ["index", "serve"]
[serve]
listen = "127.0.0.1:0"
{serve}
[ops]
listen = "127.0.0.1:0"
[auth]
mode = "static"
static_tokens = "{tokens}"
[index]
disk_floor_gb = 0
{deps}
"#,
            data = root.join("data").display(),
            tokens = tokens.display(),
        ),
    )
    .unwrap();
    config
}

/// `check-config` or `run`: whether it succeeded, and its stderr. Only for
/// a `run` that must refuse to start.
fn deps_cli(cmd: &str, config: &Path, seam: Option<&str>) -> (bool, String) {
    let mut c = Command::new(bin());
    c.args([cmd, "--config"])
        .arg(config)
        .env_remove("LANTERNFISH_TEST_DEPS")
        .stdin(Stdio::null());
    if let Some(v) = seam {
        c.env("LANTERNFISH_TEST_DEPS", v);
    }
    let out = c.output().unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// `[deps]`: `check-config` and `run` refuse what this version cannot do
/// and values that make no sense, and name the key.
#[test]
fn deps_settings_are_checked() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = dir.path();
    let not_yet = "deps.enabled = true is not available in this version; leave it false";
    for cmd in ["check-config", "run"] {
        let c = deps_config(root, "", "[deps]\nenabled = true");
        // Only the exact value `1` opens the exception for tests.
        for seam in [None, Some("0"), Some("")] {
            let (ok, err) = deps_cli(cmd, &c, seam);
            assert!(!ok && err.contains(not_yet), "{cmd} {seam:?}: {err}");
        }
        for (serve, deps, want) in [
            ("", "build_memory_mb = 511", "deps.build_memory_mb"),
            ("", "release_files = 0", "deps.release_files"),
            (
                "",
                "release_names = [\"ok/*\", \"x[\"]",
                "deps.release_names",
            ),
            ("", "release_names = [\"\"]", "deps.release_names"),
            ("", "release_name = []", "release_name"),
            ("arm = \"search\"", "enabled = true", "[deps] enabled"),
        ] {
            let c = deps_config(root, serve, &format!("[deps]\n{deps}"));
            let (ok, err) = deps_cli(cmd, &c, Some("1"));
            assert!(!ok && err.contains(want), "{cmd} {deps}: {err}");
        }
    }
    for deps in [
        "",
        "[deps]",
        "[deps]\nenabled = false\nbuild_memory_mb = 512\nrelease_files = 1\nrelease_names = []",
        "[deps]\nrelease_names = [\"release/*\"]",
    ] {
        let (ok, err) = deps_cli("check-config", &deps_config(root, "", deps), None);
        assert!(ok, "{deps}: {err}");
    }
    let c = deps_config(root, "", "[deps]\nenabled = true");
    let (ok, err) = deps_cli("check-config", &c, Some("1"));
    assert!(ok, "{err}");
}

/// `/readyz` with what differs between any two runs taken out: every age,
/// lag and time.
fn readyz_shape(ops: &str) -> (u16, Value) {
    fn strip(v: &mut Value) {
        match v {
            Value::Object(m) => {
                m.retain(|k, _| !k.ends_with("_s") && !k.ends_with("_ms"));
                m.values_mut().for_each(strip);
            }
            Value::Array(a) => a.iter_mut().for_each(strip),
            _ => {}
        }
    }
    let (st, b) = request(ops, "GET", "/readyz", None, b"");
    let mut v = serde_json::from_slice(&b).unwrap();
    strip(&mut v);
    (st, v)
}

/// With `[deps]` on (tests only), the daemon runs the build thread, whose
/// builder always fails: `/metrics` counts it, `/readyz` and the rest of
/// the daemon are as without it. With the setting off there is no trace.
#[test]
fn deps_builds_fail_alone() {
    let run = |deps: &str| {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let c = deps_config(dir.path(), "", deps);
        let mut d = common::spawn(&c, &[("LANTERNFISH_TEST_DEPS", "1".into())]);
        d.wait_query(Duration::from_secs(60));
        let ops = d.wait_ops(Duration::from_secs(60));
        (dir, d, ops)
    };
    let metrics = |ops: &str| {
        let (st, b) = request(ops, "GET", "/metrics", None, b"");
        assert_eq!(st, 200);
        String::from_utf8(b).unwrap()
    };
    let (off_dir, off, off_ops) = run("");
    let (on_dir, mut on, on_ops) = run("[deps]\nenabled = true");
    const FAILED: &str = "lf_deps_builds_total{outcome=\"failed\"} ";
    let m = common::eventually(Duration::from_secs(60), "a failed build", || {
        let m = metrics(&on_ops);
        m.lines()
            .find_map(|l| l.strip_prefix(FAILED))
            .is_some_and(|n| n != "0")
            .then_some(m)
    });
    for l in [
        "lf_deps_builds_total{outcome=\"ok\"} 0",
        "lf_deps_builds_total{outcome=\"disk_floor\"} 0",
        "lf_deps_graph_bytes 0",
    ] {
        assert!(m.lines().any(|x| x == l), "{l}: {m}");
    }
    assert!(m.contains("\nlf_deps_last_build_seconds "), "{m}");
    // No build has succeeded, so there is no time of one.
    assert!(
        !m.contains("\nlf_deps_last_success_timestamp_seconds "),
        "{m}"
    );
    assert!(
        on.log
            .lock()
            .unwrap()
            .contains("no builder in this version"),
        "{}",
        on.log.lock().unwrap()
    );
    assert!(!on_dir.path().join("data/deps/CURRENT").exists());

    let (st, ready) = readyz_shape(&on_ops);
    assert_eq!(st, 200, "{ready}");
    assert_eq!((st, ready), readyz_shape(&off_ops));
    assert!(!metrics(&off_ops).contains("lf_deps_"));
    assert!(!off_dir.path().join("data/deps").exists());
    drop(off);

    common::send_sigterm(&on.child);
    let status = common::eventually(Duration::from_secs(30), "exit after SIGTERM", || {
        on.child.try_wait().unwrap()
    });
    assert!(status.success(), "{status:?}");
}

/// `check-config` runs before every `run`: a disk that is under the floor
/// only for what `run` removes at its start is not refused, and nothing is
/// changed.
#[test]
fn check_config_counts_what_run_removes_as_free() {
    const MIB: u64 = 1 << 20;
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let config = |deps: &str| {
        let c = deps_config(dir.path(), "", deps);
        let text = std::fs::read_to_string(&c).unwrap();
        std::fs::write(&c, text.replace("disk_floor_gb = 0", "disk_floor_gb = 1")).unwrap();
        c
    };
    let c = config("");
    let deps = dir.path().join("data/deps");
    std::fs::create_dir_all(dir.path().join("data/index")).unwrap();
    std::fs::create_dir_all(deps.join("build")).unwrap();
    std::fs::write(deps.join("lock"), LOCK_MARK).unwrap();
    common::private_data_dir(&c);
    let write =
        |f: &str, mib: u64| std::fs::write(deps.join(f), vec![1u8; (mib * MIB) as usize]).unwrap();
    let check = |c: &Path, short_mib: u64| {
        let out = Command::new(bin())
            .args(["check-config", "--config"])
            .arg(c)
            .env("LANTERNFISH_TEST_DEPS", "1")
            .env(
                "LANTERNFISH_TEST_FREE_BYTES",
                ((1 << 30) - short_mib * MIB).to_string(),
            )
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        let ok = out.status.success();
        assert!(ok || err.contains("below index.disk_floor_gb"), "{err}");
        (ok, err)
    };
    assert!(!check(&c, 1).0, "nothing to remove");
    write("build/out", 8);
    let (ok, err) = check(&c, 7);
    assert!(ok, "{err}");
    let said = ["deps", "`run` removes up to 8 MiB", "disk_floor_gb"];
    assert!(said.iter().all(|s| err.contains(s)), "{err}");
    assert!(!check(&c, 9).0, "not enough");
    // Read only.
    assert_eq!(std::fs::read_dir(&deps).unwrap().count(), 2);
    assert_eq!(
        std::fs::read(deps.join("build/out")).unwrap().len(),
        8 << 20
    );

    // What `run` leaves is not counted: a file with a second name, what is
    // not the program's, all of it while a builder still writes.
    std::fs::hard_link(deps.join("build/out"), dir.path().join("second")).unwrap();
    assert!(!check(&c, 1).0, "a second name");
    std::fs::remove_file(dir.path().join("second")).unwrap();
    std::fs::rename(deps.join("build"), deps.join("theirs")).unwrap();
    assert!(!check(&c, 1).0, "not the program's");
    std::fs::rename(deps.join("theirs"), deps.join("build")).unwrap();
    std::fs::write(deps.join("lock"), "").unwrap();
    assert!(!check(&c, 1).0, "no mark");
    std::fs::write(deps.join("lock"), LOCK_MARK).unwrap();
    let held = std::fs::File::open(deps.join("lock")).unwrap();
    held.try_lock().unwrap();
    assert!(!check(&c, 1).0, "a builder writes");
    drop(held);
    assert!(check(&c, 1).0);

    // With the setting on, the graph in use stays.
    write("graph-1.db", 8);
    let current = json!({
        "file": "graph-1.db", "len": 8 * MIB, "blake3": "0".repeat(64),
        "format": "f", "input": "0".repeat(64),
    });
    std::fs::write(deps.join("CURRENT"), current.to_string()).unwrap();
    assert!(check(&c, 12).0, "the setting off");
    let on = config("[deps]\nenabled = true");
    assert!(!check(&on, 12).0, "the setting on");
    assert!(check(&on, 7).0);
}

/// With `[deps]` off, the index role removes the graph and what a killed
/// build left, and nothing else differs. A process without the index role
/// builds nothing and leaves `deps/` alone.
#[test]
fn deps_files_go_with_the_setting() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let c = deps_config(dir.path(), "", "");
    let deps = dir.path().join("data/deps");
    let fill = || {
        std::fs::create_dir_all(deps.join("build")).unwrap();
        for f in ["CURRENT", "graph-1.db", "build/out"] {
            std::fs::write(deps.join(f), "x").unwrap();
        }
        std::fs::write(deps.join("lock"), LOCK_MARK).unwrap();
    };
    fill();
    common::private_data_dir(&c);
    let run = |c: &Path| {
        let mut d = common::spawn(c, &[("LANTERNFISH_TEST_DEPS", "1".into())]);
        d.wait_query(Duration::from_secs(60));
        let ops = d.wait_ops(Duration::from_secs(60));
        (d, ops)
    };
    let metrics = |ops: &str| {
        let (st, b) = request(ops, "GET", "/metrics", None, b"");
        assert_eq!(st, 200);
        String::from_utf8(b).unwrap()
    };
    let (d, ops) = run(&c);
    common::eventually(Duration::from_secs(60), "deps/ is removed", || {
        (!deps.exists()).then_some(())
    });
    assert!(!metrics(&ops).contains("lf_deps_"));
    drop(d);

    // A removal that ended just before its last step is finished.
    let moved = deps.with_file_name("deps.removed");
    std::fs::create_dir(&deps).unwrap();
    std::fs::write(&moved, LOCK_MARK).unwrap();
    let (d, _) = run(&c);
    common::eventually(Duration::from_secs(60), "the last step", || {
        (!deps.exists() && !moved.exists()).then_some(())
    });
    drop(d);

    // Serve alone, over the generation the first process published, with
    // the setting off and on.
    fill();
    for on in ["", "[deps]\nenabled = true"] {
        let c = deps_config(dir.path(), "", on);
        let text = std::fs::read_to_string(&c).unwrap();
        std::fs::write(&c, text.replace("[\"index\", \"serve\"]", "[\"serve\"]")).unwrap();
        let (mut d, ops) = run(&c);
        assert!(!metrics(&ops).contains("lf_deps_"), "{on}");
        common::send_sigterm(&d.child);
        let status = common::eventually(Duration::from_secs(30), "exit after SIGTERM", || {
            d.child.try_wait().unwrap()
        });
        assert!(status.success(), "{status:?}");
        // The whole life of the process touched nothing.
        assert!(deps.join("build/out").exists(), "{on}");
        assert!(!d.log.lock().unwrap().contains("deps_"), "{on}");
    }
}

/// Every entry below `p` with its kind, mode, time and content.
fn tree(p: &Path) -> Vec<String> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let m = std::fs::symlink_metadata(p).unwrap();
    let t = m.file_type();
    let content = match () {
        _ if t.is_file() => format!("{:?}", std::fs::read(p).unwrap()),
        _ if t.is_symlink() => format!("{:?}", std::fs::read_link(p).unwrap()),
        _ => format!("dir {} fifo {}", t.is_dir(), t.is_fifo()),
    };
    let time = (m.mtime(), m.mtime_nsec(), m.ino());
    let mut v = vec![format!("{p:?} {:o} {time:?} {content}", m.mode())];
    if t.is_dir() {
        let mut names: Vec<_> = std::fs::read_dir(p)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        names.sort();
        v.extend(names.iter().flat_map(|n| tree(n)));
    }
    v
}

/// With a wrong `data_dir` what is at `deps/` is somebody else's. With the
/// setting off a start leaves it as it is, whatever its names, and says
/// nothing about it.
#[test]
fn deps_of_somebody_else_stay() {
    let full = |d: &Path, lock: &[u8]| {
        std::fs::create_dir_all(d.join("build/more")).unwrap();
        for f in ["CURRENT", "CURRENT.tmp", "graph-1.db", "build/more/x"] {
            std::fs::write(d.join(f), "theirs").unwrap();
        }
        std::fs::write(d.join("lock"), lock).unwrap();
    };
    type Put<'a> = &'a dyn Fn(&Path);
    let shapes: [(&str, Put<'_>); 6] = [
        ("a plain file", &|d| std::fs::write(d, "theirs").unwrap()),
        ("no lock", &|d| {
            full(d, b"");
            std::fs::remove_file(d.join("lock")).unwrap();
        }),
        ("an empty lock", &|d| full(d, b"")),
        ("a lock of theirs", &|d| full(d, b"4711\n")),
        ("a link", &|d| {
            let theirs = d.with_file_name("theirs");
            full(&theirs, b"");
            std::os::unix::fs::symlink(theirs, d).unwrap();
        }),
        ("an empty directory", &|d| std::fs::create_dir(d).unwrap()),
    ];
    for (what, put) in shapes {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let c = deps_config(dir.path(), "", "");
        let data = dir.path().join("data");
        std::fs::create_dir(&data).unwrap();
        let deps = data.join("deps");
        put(&deps);
        let look = || {
            let theirs = data.join("theirs");
            let t = theirs.exists().then(|| tree(&theirs));
            (tree(&deps), t)
        };
        let before = look();
        let mut d = common::spawn(&c, &[]);
        d.wait_query(Duration::from_secs(60));
        common::send_sigterm(&d.child);
        let status = common::eventually(Duration::from_secs(30), "exit after SIGTERM", || {
            d.child.try_wait().unwrap()
        });
        assert!(status.success(), "{what}: {status:?}");
        assert!(deps.symlink_metadata().is_ok(), "{what} is gone");
        assert_eq!(look(), before, "{what}");
        assert!(!d.log.lock().unwrap().contains("deps_"), "{what}");
    }
}

/// With the setting on (tests only) it is not taken over either: the log
/// says where it is and what to do, and the rest of the daemon goes on.
#[test]
fn deps_of_somebody_else_are_not_taken_over() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let c = deps_config(dir.path(), "", "[deps]\nenabled = true");
    common::private_data_dir(&c);
    let deps = dir.path().join("data/deps");
    std::fs::create_dir_all(deps.join("phoenix")).unwrap();
    std::fs::write(deps.join("phoenix/a.ex"), "theirs").unwrap();
    std::fs::set_permissions(&deps, std::fs::Permissions::from_mode(0o755)).unwrap();
    let before = tree(&deps);
    let mut d = common::spawn(&c, &[("LANTERNFISH_TEST_DEPS", "1".into())]);
    d.wait_query(Duration::from_secs(60));
    let said = common::eventually(Duration::from_secs(60), "the refusal", || {
        let log = d.log.lock().unwrap();
        let line = log.lines().find(|l| l.contains("deps_build_failed"));
        line.map(str::to_string)
    });
    for part in [&deps.display().to_string(), "phoenix", "correct data_dir"] {
        assert!(said.contains(part), "{part}: {said}");
    }
    common::send_sigterm(&d.child);
    let status = common::eventually(Duration::from_secs(30), "exit after SIGTERM", || {
        d.child.try_wait().unwrap()
    });
    assert!(status.success(), "{status:?}");
    assert_eq!(tree(&deps), before);
}

/// The process ends only when the thread of the graph builds has: what that
/// thread does after the shutdown is still logged. One that does not end is
/// left behind when the time for a stop is over, and that is logged.
#[test]
fn a_shutdown_waits_for_the_deps_thread() {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let end = |d: &mut common::Daemon| {
        let status = common::eventually(Duration::from_secs(30), "the end", || {
            d.child.try_wait().unwrap()
        });
        assert!(status.success(), "{status:?}");
    };
    // A generation, without which no build is due.
    let mut d = common::spawn(&deps_config(dir.path(), "", ""), &[]);
    d.wait_query(Duration::from_secs(60));
    common::eventually(Duration::from_secs(60), "a generation", || {
        dir.path().join("data/index/CURRENT").exists().then_some(())
    });
    common::send_sigterm(&d.child);
    end(&mut d);

    // The thread asks for the free disk space, and a FIFO holds it there.
    let fifo = dir.path().join("free");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let env = [
        ("LANTERNFISH_TEST_DEPS", "1".to_string()),
        (
            "LANTERNFISH_TEST_FREE_BYTES_FILE",
            fifo.display().to_string(),
        ),
    ];
    let c = deps_config(dir.path(), "", "[deps]\nenabled = true");
    let mut d = common::spawn(&c, &env);
    d.wait_query(Duration::from_secs(60));
    // Opens once somebody reads.
    let reader = || {
        common::eventually(Duration::from_secs(60), "a reader", || {
            let mut o = std::fs::OpenOptions::new();
            o.write(true).custom_flags(libc::O_NONBLOCK);
            o.open(&fifo).ok()
        })
    };
    let mut held = reader();
    common::send_sigterm(&d.child);
    common::eventually(Duration::from_secs(60), "the shutdown", || {
        let log = d.log.lock().unwrap();
        log.contains("\"event\":\"shutdown\"").then_some(())
    });
    held.write_all(b"no number").expect("the thread still runs");
    drop(held);
    end(&mut d);
    let what = "the thread's last event";
    common::eventually(Duration::from_secs(10), what, || {
        let log = d.log.lock().unwrap();
        log.contains("deps_disk_floor").then_some(())
    });
    assert!(!d.log.lock().unwrap().contains("deps_stop_timeout"));

    let mut d = common::spawn(&c, &env);
    d.wait_query(Duration::from_secs(60));
    let _held = reader();
    common::send_sigterm(&d.child);
    end(&mut d);
    common::eventually(Duration::from_secs(10), "the timeout", || {
        let log = d.log.lock().unwrap();
        log.contains("deps_stop_timeout").then_some(())
    });
}
