//! The daemon binary over HTTPS (threat model G1, `deploy.md` §3.1): the
//! query listener (REST and `/mcp`) and the operator listener terminate
//! TLS in process with an rcgen certificate; a query answers as over
//! loopback, `/mcp` takes the configured `Host`, plaintext gets nothing,
//! `healthcheck` probes the TLS operator listener, and a body over
//! `serve.limits.max_request_bytes` is refused. Offline: 127.0.0.1 only.

mod common;
mod tls_util;

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use lanternfish_core::{Engine, fixtures};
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

const ALICE: &str = "alice-token-tls-3c1d";
const BOB: &str = "bob-token-tls-77ae";
const OPS: &str = "ops-token-tls-a019-0123456789abcdef01";

/// A served fixture index with one repo (`fixtures/vendorer`) granted to
/// Gitea account 7, which alice is linked to.
fn stand(dir: &Path) -> std::path::PathBuf {
    let data = dir.join("data");
    let mut m = fixtures::build(&dir.join("fixtures")).unwrap();
    let vendorer = RepoKey::new(
        HostId::new("gitea-e2e").unwrap(),
        HostRepoId::new("vendorer").unwrap(),
    );
    for r in &mut m.repos {
        if r.repo_id != "fixtures/vendorer" {
            continue;
        }
        let dest = mirror_dir(&data.join("mirrors"), &vendorer);
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::rename(&r.mirror_path, &dest).unwrap();
        std::fs::write(
            dest.join(MARKER),
            json!({"repo_key": vendorer.encode()}).to_string(),
        )
        .unwrap();
        r.mirror_path = dest;
    }
    let idx = data.join("index");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2().index(&m, &idx).unwrap();

    let mut st = Store::open(&lanternfish_scm::store::default_path(&data)).unwrap();
    let now = UnixMillis::now();
    let host = HostId::new("gitea-e2e").unwrap();
    st.upsert_host(
        &HostRecord {
            id: host.clone(),
            base_url: "https://127.0.0.1:18443".into(),
            caps: HostCaps::defaults(HostKind::Gitea),
            guard_mode: GuardMode::FailClosed,
        },
        now,
    )
    .unwrap();
    let sw = st.begin_sweep(&host, "sync", "repo", now).unwrap();
    st.finish_sweep(sw, 1, now).unwrap();
    let ok = assess(
        &GuardConfig::default(),
        &SweepObservation {
            covered: 1,
            ..Default::default()
        },
    );
    st.upsert_repo(
        &RepoMeta {
            key: vendorer.clone(),
            repo_id: "fixtures/vendorer".into(),
            clone_url: "https://127.0.0.1:18443/x.git".into(),
            default_branch: Some("refs/heads/main".into()),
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
    for scope in [
        SnapshotScope::Repo {
            repo: vendorer.clone(),
        },
        SnapshotScope::User {
            account: lanternfish_scm::model::HostAccount {
                host: host.clone(),
                account: "7".into(),
            },
        },
    ] {
        let grants = match scope {
            SnapshotScope::Repo { .. } => vec![Grant {
                subject: Subject::Account("7".into()),
                unit: AclUnit::Repo {
                    repo: vendorer.clone(),
                },
                level: None,
                evidence_as_of: None,
            }],
            _ => vec![],
        };
        st.commit_perm_snapshot(
            &PermSnapshot {
                scope,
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
    }
    data
}

#[test]
fn query_mcp_and_ops_over_https() {
    let _g = common::serial();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let data = stand(dir.path());
    let p = tls_util::pki(
        &dir.path().join("pki"),
        &["127.0.0.1", "search.example.test"],
    );
    let tokens = dir.path().join("tokens.json");
    common::private_file(
        &tokens,
        &json!({"tokens": [
            {"blake3": common::hash(ALICE), "principal": {"id": "alice", "display": "alice@example.test"}},
            {"blake3": common::hash(BOB), "principal": {"id": "bob", "display": "bob@example.test"}},
        ]})
        .to_string(),
    );
    let ops_token = dir.path().join("ops.token");
    common::private_file(&ops_token, &format!("{OPS}\n"));
    let toml = |ops_listen: &str| {
        format!(
            r#"
data_dir = "{data}"
roles = ["serve"]

[serve]
listen = "127.0.0.1:0"
transport = "tls"
allowed_hosts = ["search.example.test"]

[serve.tls]
cert_file = "{cert}"
key_file = "{key}"

[serve.limits]
max_request_bytes = 4096

[ops]
listen = "{ops_listen}"
token = "file:{ops}"
transport = "tls"

[auth]
mode = "static"
static_tokens = "{tokens}"

[[host]]
id = "gitea-e2e"
kind = "gitea"
base_url = "https://127.0.0.1:18443"

[[principal]]
id = "alice"
links = {{ gitea-e2e = {{ id = "7" }} }}

[[principal]]
id = "bob"
"#,
            data = data.display(),
            cert = p.cert.display(),
            key = p.key.display(),
            ops = ops_token.display(),
            tokens = tokens.display(),
        )
    };
    let config = dir.path().join("lanternfish.toml");
    std::fs::write(&config, toml("127.0.0.1:0")).unwrap();
    common::private_data_dir(&config);
    let out = Command::new(common::bin())
        .args(["check-config", "--config"])
        .arg(&config)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // The sync role's config apply (review M3: serve-only does not).
    common::apply_config_identity(&config);
    let mut d = common::spawn(&config, &[]);
    let q = d.wait_query(Duration::from_secs(60));
    let cc = tls_util::client_config(&p.ca, None);
    let call = |name: &str, host: &str, path: &str, token: Option<&str>, body: &Value| {
        tls_util::https(
            &q,
            name,
            host,
            cc.clone(),
            "POST",
            path,
            token,
            body.to_string().as_bytes(),
        )
        .unwrap()
    };

    // A query over HTTPS answers as over loopback: alice sees vendorer,
    // bob gets the uniform unknown_repo, no token gets 401.
    let args = json!({"repo": "fixtures/vendorer"});
    let r = call("127.0.0.1", &q, "/v1/tools/list_refs", Some(ALICE), &args);
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    let v: Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(v["perm_source"], "synced");
    let r = call("127.0.0.1", &q, "/v1/tools/list_refs", Some(BOB), &args);
    let v: Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(v["error"]["code"], "unknown_repo", "{v}");
    let r = call("127.0.0.1", &q, "/v1/tools/list_refs", None, &args);
    assert_eq!(r.status, 401);
    // The search endpoint over the name agents use (SNI and Host).
    let r = call(
        "search.example.test",
        "search.example.test",
        "/v1/tools/search_code",
        Some(ALICE),
        &json!({"query": "NewHttpClient", "mode": "files"}),
    );
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    assert!(String::from_utf8_lossy(&r.body).contains("fixtures/vendorer"));

    // MCP: the configured Host is accepted, another is refused.
    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "tls-test", "version": "0"}}});
    let r = call(
        "search.example.test",
        "search.example.test",
        "/mcp",
        Some(ALICE),
        &init,
    );
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    assert!(String::from_utf8_lossy(&r.body).contains("serverInfo"));
    // The name with the listener's port (what agents send for
    // https://search.example.test:<port>/mcp): a bare allowed name
    // matches any port.
    let port = q.rsplit(':').next().unwrap();
    let r = call(
        "search.example.test",
        &format!("search.example.test:{port}"),
        "/mcp",
        Some(ALICE),
        &init,
    );
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    let r = call(
        "search.example.test",
        "evil.example.test",
        "/mcp",
        Some(ALICE),
        &init,
    );
    assert_ne!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));

    // serve.limits.max_request_bytes = 4096: a larger body is refused.
    let big = json!({"query": "x".repeat(5000)});
    let r = call("127.0.0.1", &q, "/v1/tools/search_code", Some(ALICE), &big);
    assert_eq!(r.status, 413);

    // Plaintext to the TLS port: never an answer.
    let raw = tls_util::plain_raw(&q, "POST", "/v1/tools/list_refs", Some(ALICE));
    assert!(
        !String::from_utf8_lossy(&raw).contains("HTTP/1.1 200"),
        "{raw:?}"
    );

    // The operator listener over TLS, and `healthcheck` against it.
    let o = d.ops.lock().unwrap().clone();
    let r = tls_util::https(
        &o,
        "127.0.0.1",
        &o,
        cc.clone(),
        "GET",
        "/readyz",
        Some(OPS),
        b"",
    )
    .unwrap();
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    let probe = dir.path().join("probe.toml");
    std::fs::write(&probe, toml(&o)).unwrap();
    let out = Command::new(common::bin())
        .args(["healthcheck", "--config"])
        .arg(&probe)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // No token in the logs, and the listeners say they use TLS.
    let log = d.log.lock().unwrap().clone();
    for t in [ALICE, BOB, OPS] {
        assert!(!log.contains(t));
    }
    // `listening` of both listeners (the query listener's `bound` too).
    let tls_listening = log
        .lines()
        .filter(|l| l.contains("\"event\":\"listening\"") && l.contains("\"transport\":\"tls\""))
        .count();
    assert_eq!(tls_listening, 2, "{log}");
    assert!(
        log.lines()
            .any(|l| l.contains("\"event\":\"bound\"") && l.contains("\"transport\":\"tls\"")),
        "{log}"
    );
    d.kill9();
}

/// R128 round 2 (R2-L1): the empty-`allowed_hosts` warning of
/// `check-config` is also logged at warn level when the daemon starts, as
/// `published_loopback` is, so an upgrade that skips `check-config` still
/// leaves a line. With a list there is no such line.
#[test]
fn an_empty_allowed_hosts_is_logged_at_start() {
    let _g = common::serial();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let data = stand(dir.path());
    let p = tls_util::pki(&dir.path().join("pki"), &["127.0.0.1"]);
    let tokens = dir.path().join("tokens.json");
    common::private_file(
        &tokens,
        &json!({"tokens": [
            {"blake3": common::hash(ALICE), "principal": {"id": "alice", "display": "alice@example.test"}},
        ]})
        .to_string(),
    );
    let toml = |hosts: &str| {
        format!(
            r#"
data_dir = "{data}"
roles = ["serve"]

[serve]
listen = "127.0.0.1:0"
transport = "tls"
{hosts}

[serve.tls]
cert_file = "{cert}"
key_file = "{key}"

[auth]
mode = "static"
static_tokens = "{tokens}"

[[host]]
id = "gitea-e2e"
kind = "gitea"
base_url = "https://127.0.0.1:18443"

[[principal]]
id = "alice"
links = {{ gitea-e2e = {{ id = "7" }} }}
"#,
            data = data.display(),
            cert = p.cert.display(),
            key = p.key.display(),
            tokens = tokens.display(),
        )
    };
    let warned = |log: &str| {
        log.lines()
            .filter(|l| {
                l.contains("\"event\":\"allowed_hosts_empty\"") && l.contains("\"level\":\"warn\"")
            })
            .count()
    };
    let config = dir.path().join("lanternfish.toml");
    for (hosts, want) in [("", 1), ("allowed_hosts = [\"search.example.test\"]", 0)] {
        std::fs::write(&config, toml(hosts)).unwrap();
        common::private_data_dir(&config);
        common::apply_config_identity(&config);
        let mut d = common::spawn(&config, &[]);
        d.wait_query(Duration::from_secs(60));
        let log = d.log.lock().unwrap().clone();
        d.kill9();
        assert_eq!(warned(&log), want, "{hosts:?}: {log}");
        if want == 1 {
            let line = log
                .lines()
                .find(|l| l.contains("\"event\":\"allowed_hosts_empty\""))
                .unwrap();
            assert!(line.contains("allowed_hosts = ["), "{line}");
            assert!(!line.contains(ALICE), "{line}");
        }
    }
}
