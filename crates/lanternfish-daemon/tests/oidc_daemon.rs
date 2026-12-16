//! The daemon binary in OIDC mode, end to end and offline (design
//! `deploy.md` §2.8 item 6): the key set comes from a localhost TLS
//! server (TEST-ONLY CA) through discovery; tokens minted here become
//! principals; an IdP link claim links the principal to its Gitea account
//! once the writer commits, and a newer token without the claim unlinks it
//! on that very request; an expired token, and a correctly signed one for
//! another audience or from another issuer, are refused on the tool and
//! MCP routes alike, with one uniform 401 (body and headers, whatever the
//! target) whose challenge names the RFC 9728 metadata; the metadata is
//! the same fixed document for every caller; readiness and metrics report
//! the key set; and no token material or non-principal claim reaches the
//! log.

mod common;
mod oidc_util;

use std::collections::BTreeMap;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use lanternfish_core::{Engine, fixtures};
use lanternfish_index::SpikeEngine;
use lanternfish_scm::caps::{HostCaps, HostKind};
use lanternfish_scm::fetch::{MARKER, mirror_dir};
use lanternfish_scm::guard::{GuardConfig, GuardMode, SweepObservation, assess};
use lanternfish_scm::model::{
    AclUnit, Grant, Granularity, HostAccount, HostId, HostRepoId, IdentityId, PermSnapshot,
    RepoKey, RepoMeta, SnapshotScope, Subject, UnixMillis, Visibility,
};
use lanternfish_scm::store::{HostRecord, Store};
use oidc_util::{RSA_A, Signer, TlsServer, jwks};
use serde_json::{Value, json};

const OPS: &str = "ops-token-3c9a71-0123456789abcdef01";
const MARK: &str = "claim-marker-5e0f2b@example.test";
const RESOURCE: &str = "https://search.example.test/mcp";
const META_URL: &str = "https://search.example.test/.well-known/oauth-protected-resource/mcp";

/// Requests [`probe`] has sent, retries included: the server counts a
/// refusal before a reset can lose its answer, so the exact metric
/// counts are checked against attempts, not against requests.
static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);

/// One request, retried when the connection is reset: a 401 is sent
/// before the body is read, and closing a socket with unread input can
/// reset it before the client reads the answer (TM G2).
fn probe(
    addr: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, Vec<(String, String)>, Vec<u8>) {
    for _ in 0..4 {
        ATTEMPTS.fetch_add(1, Ordering::SeqCst);
        let r = std::panic::catch_unwind(|| {
            common::request_full(addr, method, path, token, headers, body)
        });
        if let Ok(r) = r {
            return r;
        }
    }
    ATTEMPTS.fetch_add(1, Ordering::SeqCst);
    common::request_full(addr, method, path, token, headers, body)
}

fn key(h: &str, n: &str) -> RepoKey {
    RepoKey::new(HostId::new(h).unwrap(), HostRepoId::new(n).unwrap())
}

fn now_s() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// The fixture index and the store as the sync role would leave it:
/// `edge` (plain git, explicit grant) and `vendorer` (Gitea, account 7).
fn world(data: &std::path::Path, fixtures_dir: &std::path::Path) {
    let mut m = fixtures::build(fixtures_dir).unwrap();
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

    let mut st = Store::open(&lanternfish_scm::store::default_path(data)).unwrap();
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
    for (k, id, grants) in [
        (&edge, "fixtures/edge", vec![]),
        (
            &vendorer,
            "fixtures/vendorer",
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
    }
    st.commit_perm_snapshot(
        &PermSnapshot {
            scope: SnapshotScope::User {
                account: HostAccount {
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

#[test]
fn oidc_mode_end_to_end() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let data = dir.path().join("data");
    world(&data, &dir.path().join("fixtures"));

    let signer = Signer::rsa(RSA_A, "k1");
    let srv = TlsServer::start();
    let iss = format!("{}/realms/lf", srv.origin());
    srv.route(
        "/realms/lf/.well-known/openid-configuration",
        200,
        &[],
        json!({"issuer": iss, "jwks_uri": format!("{iss}/certs")})
            .to_string()
            .into_bytes(),
    );
    srv.route("/realms/lf/certs", 200, &[], jwks(&[&signer]));
    let ca = dir.path().join("ca.pem");
    std::fs::write(&ca, oidc_util::CA_PEM).unwrap();
    let ops_token = dir.path().join("ops.token");
    common::private_file(&ops_token, &format!("{OPS}\n"));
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
mode = "oidc"

[auth.oidc]
issuer = "{iss}"
audience = "lanternfish"
resource = "{RESOURCE}"
principal_prefix = "oidc:"
display_claim = "email"
ca_file = "{ca}"
link_claims = {{ gitea-e2e = {{ claim = "gitea_id" }} }}

[[host]]
id = "gitea-e2e"
kind = "gitea"
base_url = "https://127.0.0.1:18443"

[[host]]
id = "local"
kind = "plain_git"
base_url = "file:///srv/git"

[[principal]]
id = "oidc:alice"

[[grant]]
host = "local"
repo = "file:///srv/git/edge.git"
principals = ["oidc:alice"]
"#,
            data = data.display(),
            ops = ops_token.display(),
            ca = ca.display(),
        ),
    )
    .unwrap();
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
    let ops = d.ops.lock().unwrap().clone();
    common::eventually(Duration::from_secs(20), "key set fetched", || {
        let (st, b) = common::request(&ops, "GET", "/readyz", Some(OPS), b"");
        let r: Value = serde_json::from_slice(&b).ok()?;
        (st == 200 && r["auth"]["oidc"]["state"] == "ok").then_some(())
    });

    let t = now_s();
    let claims = |iat: u64, exp: u64, link: bool| {
        let mut p = json!({"iss": iss, "aud": "lanternfish", "sub": "alice",
                           "email": MARK, "iat": iat, "exp": exp});
        if link {
            p["gitea_id"] = json!("7");
        }
        p
    };
    let linked = signer.token(&claims(t - 20, t + 600, true));
    let edge = json!({"repo": "fixtures/edge"});
    let vendorer = json!({"repo": "fixtures/vendorer"});
    let (st, b) = common::tool(&q, &linked, "list_refs", edge.clone());
    assert_eq!(st, 200, "{b}");
    // The IdP link appears once the writer commits it.
    common::eventually(Duration::from_secs(10), "IdP link committed", || {
        (common::tool(&q, &linked, "list_refs", vendorer.clone()).0 == 200).then_some(())
    });
    // A newer token without the claim: unlinked on this very request.
    let unlinked = signer.token(&claims(t - 10, t + 600, false));
    let (st_v, v) = common::tool(&q, &unlinked, "list_refs", vendorer.clone());
    let (st_n, n) = common::tool(&q, &unlinked, "list_refs", json!({"repo": "fixtures/nope"}));
    assert_eq!(
        (st_v, &v["error"]["code"]),
        (st_n, &n["error"]["code"]),
        "{v}"
    );
    let (_, s) = common::tool(&q, &unlinked, "search_code", json!({"query": "func"}));
    assert_eq!(s["complete"], false, "{s}");
    assert!(
        s.to_string()
            .contains("not linked to an account on this host"),
        "{s}"
    );
    // The older token cannot bring the link back.
    assert_ne!(
        common::tool(&q, &linked, "list_refs", vendorer.clone()).0,
        200
    );
    // The explicit grant is unaffected.
    assert_eq!(
        common::tool(&q, &unlinked, "list_refs", edge.clone()).0,
        200
    );

    // Uniform 401s: expired, garbage, unknown kid, no header, and two
    // tokens signed by the trusted key that fail only the claims check (a
    // wrong audience, a wrong issuer); tool and MCP; for a visible
    // (`edge`), an invisible (`vendorer`) and a nonexistent repository.
    // Status, headers and body are compared, not just the body.
    let expired = signer.token(&claims(t - 4000, t - 3600, true));
    let other = Signer::ec("k9").token(&claims(t, t + 600, true));
    let mut wrong_aud = claims(t - 10, t + 600, false);
    wrong_aud["aud"] = json!("lanternfish-other");
    let wrong_aud = signer.token(&wrong_aud);
    let mut aud_list = claims(t - 10, t + 600, false);
    aud_list["aud"] = json!(["account", RESOURCE]);
    let aud_list = signer.token(&aud_list);
    let mut wrong_iss = claims(t - 10, t + 600, false);
    wrong_iss["iss"] = json!(format!("{iss}/"));
    let wrong_iss = signer.token(&wrong_iss);
    // The same claims with the right audience pass: the refusals above
    // are the audience and the issuer, nothing else.
    assert_eq!(
        common::tool(
            &q,
            &signer.token(&claims(t - 10, t + 600, false)),
            "list_refs",
            edge.clone()
        )
        .0,
        200
    );
    let targets = [
        edge.clone(),
        vendorer.clone(),
        json!({"repo": "fixtures/nope"}),
    ];
    let mut seen = Vec::new();
    // Attempts per refusal reason (operator-only), for the metrics below.
    let mut attempts: BTreeMap<&str, usize> = BTreeMap::new();
    for (tok, reason) in [
        (Some(expired.as_str()), "expired"),
        (Some("garbage"), "malformed"),
        (Some(other.as_str()), "unknown_kid"),
        (Some(wrong_aud.as_str()), "claims"),
        (Some(aud_list.as_str()), "claims"),
        (Some(wrong_iss.as_str()), "claims"),
        (None, "none"),
    ] {
        let before = ATTEMPTS.load(Ordering::SeqCst);
        for target in &targets {
            let r = probe(
                &q,
                "POST",
                "/v1/tools/list_refs",
                tok,
                &[],
                target.to_string().as_bytes(),
            );
            assert_eq!(r.0, 401, "tool {target}");
            seen.push(r);
            let call = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
                "name":"list_refs","arguments": target}});
            let r = probe(
                &q,
                "POST",
                "/mcp",
                tok,
                &[("Accept", "application/json, text/event-stream")],
                call.to_string().as_bytes(),
            );
            assert_eq!(r.0, 401, "MCP with a refused token, {target}");
            seen.push(r);
        }
        let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-06-18","capabilities":{},
            "clientInfo":{"name":"t","version":"0"}}});
        let r = probe(&q, "POST", "/mcp", tok, &[], init.to_string().as_bytes());
        assert_eq!(r.0, 401, "MCP initialize with a refused token");
        seen.push(r);
        *attempts.entry(reason).or_default() += ATTEMPTS.load(Ordering::SeqCst) - before;
    }
    // 7 requests per token (3 targets × (tool, MCP call), and MCP
    // initialize), more only if a reset forced a retry.
    assert!(attempts["claims"] >= 21 && attempts["expired"] >= 7);
    assert!(
        seen.windows(2).all(|w| w[0] == w[1]),
        "401s differ: {:?}",
        seen.iter()
            .map(|(s, h, b)| (s, h, String::from_utf8_lossy(b)))
            .collect::<std::collections::BTreeSet<_>>()
    );
    let challenge = seen[0]
        .1
        .iter()
        .find(|(k, _)| k == "www-authenticate")
        .map(|(_, v)| v.clone());
    assert_eq!(
        challenge.as_deref(),
        Some(format!("Bearer resource_metadata=\"{META_URL}\"").as_str())
    );

    // The RFC 9728 document: unauthenticated, at the path the challenge
    // names (only there), the same bytes whatever the caller sends (Host,
    // forwarding headers, Origin, a refused or a valid token).
    let want = json!({"resource": RESOURCE, "authorization_servers": [iss]});
    let meta_path = META_URL
        .strip_prefix("https://search.example.test")
        .unwrap();
    let mut docs = Vec::new();
    {
        let path = meta_path;
        for (tok, hs) in [
            (None, vec![]),
            (Some("garbage"), vec![]),
            (Some(unlinked.as_str()), vec![]),
            (
                None,
                vec![
                    ("X-Forwarded-Host", "evil.example"),
                    ("X-Forwarded-Proto", "http"),
                    ("Forwarded", "host=evil.example;proto=http"),
                    ("Origin", "http://evil.example"),
                ],
            ),
        ] {
            let r = probe(&q, "GET", path, tok, &hs, b"");
            assert_eq!(r.0, 200, "{path} {tok:?} {hs:?}");
            assert_eq!(serde_json::from_slice::<Value>(&r.2).unwrap(), want);
            docs.push(r);
        }
    }
    assert!(
        docs.windows(2).all(|w| w[0] == w[1]),
        "metadata responses differ"
    );
    // Nothing else under the well-known prefix: an unknown path there is
    // the API's unknown-path answer (the bearer layer's 401, unauthenticated).
    // The root location belongs to the resource `https://search.example.test`
    // (RFC 9728 §3.3), not to `RESOURCE`, so it serves nothing either.
    for path in [
        "/.well-known/oauth-protected-resource",
        "/.well-known/oauth-protected-resource/other",
        "/.well-known/oauth-authorization-server",
        "/.well-known/openid-configuration",
    ] {
        let r = probe(&q, "GET", path, None, &[], b"");
        assert_eq!(r, seen[0], "{path}");
    }
    // A valid token passes the MCP bearer layer.
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}});
    assert_ne!(
        common::request(
            &q,
            "POST",
            "/mcp",
            Some(&unlinked),
            init.to_string().as_bytes()
        )
        .0,
        401
    );

    // Operator view.
    let (st, b) = common::request(&ops, "GET", "/metrics", Some(OPS), b"");
    assert_eq!(st, 200);
    let m = String::from_utf8(b).unwrap();
    // Exact: every attempt with each token was refused for its own
    // reason. The wrong audience, the audience list without lanternfish,
    // and the wrong issuer reached the claims check, and failed only there.
    for reason in ["expired", "malformed", "unknown_kid", "claims"] {
        let want = format!(
            "lf_auth_failures_total{{mode=\"oidc\",reason=\"{reason}\"}} {}\n",
            attempts[reason]
        );
        assert!(m.contains(&want), "{want}\n{m}");
    }
    for want in [
        "lf_oidc_jwks_keys 1",
        "lf_oidc_jwks_refresh_total{outcome=\"ok\"}",
    ] {
        assert!(m.contains(want), "{want}\n{m}");
    }
    assert!(!m.contains("lf_oidc_link_writes_total 0"), "{m}");

    // SIGTERM, then the log: JSON, and no token segment, key or claim
    // value other than the principal id.
    common::send_sigterm(&d.child);
    let deadline = Instant::now() + Duration::from_secs(30);
    while d.child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "no exit after SIGTERM");
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(100));
    let log = d.log.lock().unwrap().clone();
    assert!(log.contains("\"event\":\"oidc_jwks_refreshed\""), "{log}");
    assert!(log.contains("\"event\":\"idp_link_written\""), "{log}");
    assert!(log.contains("\"event\":\"auth_refused\""), "{log}");
    for tok in [&linked, &unlinked, &expired, &other, &wrong_aud, &wrong_iss] {
        for seg in tok.split('.') {
            assert!(!log.contains(seg), "a token segment reached the log");
        }
    }
    for secret in [MARK, OPS, signer.jwk()["n"].as_str().unwrap()] {
        assert!(!log.contains(secret), "{secret} reached the log");
    }
}
