//! The Bitbucket Cloud IdP link claim, end to end through the daemon
//! binary in OIDC mode (R134, rehearsal prep P5): `[auth.oidc]
//! link_claims = { bbc = { claim = "bbc_uuid" } }`.
//!
//! - A token whose claim is the account uuid in the canonical form (braced,
//!   lower case) links its principal to that Bitbucket account once the
//!   writer commits, and the account's grants reach the principal.
//! - Any other form (upper case, unbraced, junk, a number) is refused
//!   (`canonical_bbc_uuid`): no link is written, and nothing the account
//!   could read is visible. Fail closed: a newer token whose claim turns
//!   upper case unlinks on that very request.
//! - An operator `[[principal]]` link wins over the claim: a claim naming
//!   an account operator-linked to another principal is refused (deploy.md
//!   §2.6), and the claimant keeps only its own operator link.
//! - An unlinked user's search is never broader than nothing: disclosed as
//!   incomplete ("not linked to an account on this host"), the same answer
//!   as a refused-form user's, with no Bitbucket result.

mod common;
mod oidc_util;

use std::process::Command;
use std::time::{Duration, SystemTime};

use lanternfish_core::{Engine, fixtures};
use lanternfish_index::SpikeEngine;
use lanternfish_scm::caps::{HostCaps, HostKind};
use lanternfish_scm::fetch::{MARKER, mirror_dir};
use lanternfish_scm::guard::{GuardConfig, GuardMode, SweepObservation, assess};
use lanternfish_scm::model::{
    AclUnit, Grant, Granularity, HostAccount, HostId, HostRepoId, IdentityId, PermSnapshot,
    PrincipalId, RepoKey, RepoMeta, SnapshotScope, Subject, UnixMillis, Visibility,
};
use lanternfish_scm::store::{HostRecord, LinkSource, Store};
use oidc_util::{RSA_A, Signer, TlsServer, jwks};
use serde_json::{Value, json};

const OPS: &str = "ops-token-b7d104-0123456789abcdef01";
const RESOURCE: &str = "https://search.example.test/mcp";
const API: &str = "https://api.bbc.example.test";

/// The stand fixture's accounts (`bbcloud/stand.json`).
const ALICE: &str = "{e0000000-0000-4000-8000-000000000003}";
const BOB: &str = "{e0000000-0000-4000-8000-000000000004}";
const OWNER: &str = "{e0000000-0000-4000-8000-000000000002}";
const DAVE: &str = "{e0000000-0000-4000-8000-000000000006}";

/// `app` (read by alice and bob) and `secret` (read by owner only).
const APP: &str = "{f0000000-0000-4000-8000-00000000000a}";
const SECRET: &str = "{f0000000-0000-4000-8000-00000000000b}";

fn key(n: &str) -> RepoKey {
    RepoKey::new(HostId::new("bbc").unwrap(), HostRepoId::new(n).unwrap())
}

fn now_s() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// The index and the store as the sync role would leave them: the
/// fixtures' `vendorer` as Bitbucket repo `app`, `edge` as `secret`, both
/// private, with a user snapshot for each account.
fn world(data: &std::path::Path, fixtures_dir: &std::path::Path) {
    let mut m = fixtures::build(fixtures_dir).unwrap();
    for r in &mut m.repos {
        let k = match r.repo_id.as_str() {
            "fixtures/vendorer" => key(APP),
            "fixtures/edge" => key(SECRET),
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
    let host = HostId::new("bbc").unwrap();
    st.upsert_host(
        &HostRecord {
            id: host.clone(),
            base_url: API.into(),
            caps: HostCaps::defaults(HostKind::Bbc),
            guard_mode: GuardMode::FailClosed,
        },
        now,
    )
    .unwrap();
    let sw = st.begin_sweep(&host, "sync", "repo", now).unwrap();
    st.finish_sweep(sw, 2, now).unwrap();
    let ok = assess(
        &GuardConfig::default(),
        &SweepObservation {
            covered: 2,
            ..Default::default()
        },
    );
    let grant = |k: &RepoKey, account: &str| Grant {
        subject: Subject::Account(account.into()),
        unit: AclUnit::Repo { repo: k.clone() },
        level: None,
        evidence_as_of: None,
    };
    for (id, name, grants) in [
        (
            APP,
            "fixtures/vendorer",
            vec![grant(&key(APP), ALICE), grant(&key(APP), BOB)],
        ),
        (SECRET, "fixtures/edge", vec![grant(&key(SECRET), OWNER)]),
    ] {
        let k = key(id);
        st.upsert_repo(
            &RepoMeta {
                key: k.clone(),
                repo_id: name.into(),
                clone_url: "https://bbc.example.test/acme/x.git".into(),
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
                scope: SnapshotScope::Repo { repo: k },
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
    for account in [ALICE, BOB, OWNER] {
        st.commit_perm_snapshot(
            &PermSnapshot {
                scope: SnapshotScope::User {
                    account: HostAccount {
                        host: host.clone(),
                        account: account.into(),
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
}

/// `(source, account)` of the principal's Bitbucket links in the store.
fn links(store: &Store, p: &str) -> Vec<(LinkSource, String)> {
    store
        .perm_facts(&PrincipalId(p.into()))
        .unwrap()
        .links
        .into_iter()
        .filter(|l| l.host.as_str() == "bbc")
        .map(|l| (l.source, l.account))
        .collect()
}

/// Raw IdP rows of `p` on the `bbc` host, unfiltered by the reader.
fn idp_rows(data: &std::path::Path, p: &str) -> i64 {
    rusqlite::Connection::open(lanternfish_scm::store::default_path(data))
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM account_link
             WHERE principal_id = ?1 AND host_id = 'bbc' AND link_source = 'idp'",
            [p],
            |r| r.get(0),
        )
        .unwrap()
}

/// Wait until `lf_oidc_link_conflicts_total` is present and at least `n`:
/// the writer has refused that many claims.
fn wait_conflicts(ops: &str, n: u64) {
    common::eventually(Duration::from_secs(10), "link conflicts counted", || {
        let (st, b) = common::request(ops, "GET", "/metrics", Some(OPS), b"");
        assert_eq!(st, 200);
        let m = String::from_utf8(b).unwrap();
        let v: u64 = m
            .lines()
            .find_map(|l| l.strip_prefix("lf_oidc_link_conflicts_total "))?
            .trim()
            .parse()
            .ok()?;
        (v >= n).then_some(())
    });
}

/// A search answer without its timing fields.
fn shape(v: &Value) -> Value {
    json!({"complete": v["complete"], "results": v["results"], "skipped": v["skipped"]})
}

/// The IdP, the files and the config of one stand; the daemon is
/// started (and restarted) from it.
struct Stand {
    dir: tempfile::TempDir,
    data: std::path::PathBuf,
    config: std::path::PathBuf,
    signer: Signer,
    _srv: TlsServer,
    iss: String,
}

impl Stand {
    fn new() -> Self {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let data = dir.path().join("data");
        world(&data, &dir.path().join("fixtures"));
        let signer = Signer::rsa(RSA_A, "k1");
        let srv = TlsServer::start();
        let iss = format!("{}/realms/bbc", srv.origin());
        srv.route(
            "/realms/bbc/.well-known/openid-configuration",
            200,
            &[],
            json!({"issuer": iss, "jwks_uri": format!("{iss}/certs")})
                .to_string()
                .into_bytes(),
        );
        srv.route("/realms/bbc/certs", 200, &[], jwks(&[&signer]));
        std::fs::write(dir.path().join("ca.pem"), oidc_util::CA_PEM).unwrap();
        common::private_file(&dir.path().join("ops.token"), &format!("{OPS}\n"));
        common::private_file(&dir.path().join("bbc-perms.token"), "perms-token-unused\n");
        let config = dir.path().join("lanternfish.toml");
        Stand {
            dir,
            data,
            config,
            signer,
            _srv: srv,
            iss,
        }
    }

    /// Write the config with these `[[principal]]` blocks, check it and
    /// apply its operator links (the sync role's config apply).
    fn configure(&self, principals: &str) {
        let p = |f: &str| self.dir.path().join(f).display().to_string();
        std::fs::write(
            &self.config,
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
ca_file = "{ca}"
link_claims = {{ bbc = {{ claim = "bbc_uuid" }} }}

[[host]]
id = "bbc"
kind = "bbc"
base_url = "{API}"
webhooks = false

[host.sync_identity]
cred_kind = "api_token"
secret = "file:{perms}"

[host.bbc]
workspaces = ["acme"]
{principals}"#,
                data = self.data.display(),
                iss = self.iss,
                ops = p("ops.token"),
                ca = p("ca.pem"),
                perms = p("bbc-perms.token"),
            ),
        )
        .unwrap();
        common::private_data_dir(&self.config);
        let out = Command::new(common::bin())
            .args(["check-config", "--config"])
            .arg(&self.config)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        common::apply_config_identity(&self.config);
    }

    /// Start the daemon; wait for its query listener and the key set.
    fn start(&self) -> (common::Daemon, String, String) {
        let mut d = common::spawn(&self.config, &[]);
        let q = d.wait_query(Duration::from_secs(60));
        let ops = d.ops.lock().unwrap().clone();
        common::eventually(Duration::from_secs(20), "key set fetched", || {
            let (st, b) = common::request(&ops, "GET", "/readyz", Some(OPS), b"");
            let r: Value = serde_json::from_slice(&b).ok()?;
            (st == 200 && r["auth"]["oidc"]["state"] == "ok").then_some(())
        });
        (d, q, ops)
    }

    /// A token for `sub` issued at `iat`, with `bbc_uuid` when given.
    fn token(&self, sub: &str, iat: u64, claim: Option<Value>) -> String {
        let mut p = json!({"iss": self.iss, "aud": "lanternfish", "sub": sub,
                           "iat": iat, "exp": now_s() + 600});
        if let Some(c) = claim {
            p["bbc_uuid"] = c;
        }
        self.signer.token(&p)
    }

    fn store(&self) -> Store {
        Store::open(&lanternfish_scm::store::default_path(&self.data)).unwrap()
    }
}

/// Hidden equals absent: `args` answers with the status and error code
/// of a nonexistent repo.
fn absent(q: &str, tok: &str, args: &Value) {
    let (st, v) = common::tool(q, tok, "list_refs", args.clone());
    let (st_n, n) = common::tool(q, tok, "list_refs", json!({"repo": "fixtures/nope"}));
    assert_ne!(st, 200, "{args} visible: {v}");
    assert_eq!(
        (st, &v["error"]["code"]),
        (st_n, &n["error"]["code"]),
        "{v}"
    );
}

fn visible(q: &str, tok: &str, args: &Value) -> bool {
    common::tool(q, tok, "list_refs", args.clone()).0 == 200
}

#[test]
fn bbc_link_claim_links_only_the_canonical_uuid_and_an_operator_link_wins() {
    let stand = Stand::new();
    stand.configure(&format!(
        r#"
[[principal]]
id = "oidc:bob"
links = {{ bbc = {{ id = "{BOB}" }} }}

[[principal]]
id = "oidc:carol"
links = {{ bbc = {{ id = "{OWNER}" }} }}
"#
    ));
    let (_d, q, ops) = stand.start();
    let data = &stand.data;
    let token = |sub: &str, iat: u64, claim: Option<Value>| stand.token(sub, iat, claim);
    let absent = |tok: &str, args: &Value| absent(&q, tok, args);

    let t = now_s();
    let app = json!({"repo": "fixtures/vendorer"});
    let secret = json!({"repo": "fixtures/edge"});

    // Refused forms of owner's uuid (owner can read `secret`), each its
    // own principal; bob (operator-linked to his own account) claiming
    // owner's, which is operator-linked to carol; dave with no claim. The
    // refused forms write nothing and queue nothing; bob's refusal is
    // awaited on the conflict counter below.
    let refused: Vec<(&str, Value)> = vec![
        ("upper", json!(OWNER.to_uppercase())),
        ("unbraced", json!(OWNER.trim_matches(['{', '}']))),
        ("spaced", json!(format!(" {OWNER}"))),
        ("junk", json!("not-a-uuid")),
        ("number", json!(2)),
    ];
    let mut refused_tokens = Vec::new();
    for (sub, claim) in &refused {
        let tok = token(sub, t - 30, Some(claim.clone()));
        absent(&tok, &secret);
        refused_tokens.push((*sub, tok));
    }
    let bob = token("bob", t - 30, Some(json!(OWNER)));
    assert_eq!(common::tool(&q, &bob, "list_refs", app.clone()).0, 200);
    let dave = token("dave", t - 30, None);
    absent(&dave, &app);
    let alice = token("alice", t - 30, Some(json!(ALICE)));
    common::eventually(
        Duration::from_secs(10),
        "alice's IdP link committed",
        || (common::tool(&q, &alice, "list_refs", app.clone()).0 == 200).then_some(()),
    );

    let store = Store::open(&lanternfish_scm::store::default_path(data)).unwrap();
    assert_eq!(
        links(&store, "oidc:alice"),
        vec![(LinkSource::Idp, ALICE.to_string())]
    );
    for (sub, _) in &refused {
        assert_eq!(links(&store, &format!("oidc:{sub}")), vec![], "{sub}");
    }
    assert_eq!(links(&store, "oidc:dave"), vec![]);
    // bob's claim was refused (ConflictOperator) before reading his links.
    wait_conflicts(&ops, 1);
    assert_eq!(
        links(&store, "oidc:carol"),
        vec![(LinkSource::Operator, OWNER.to_string())]
    );
    // The operator link wins: owner's account stays carol's, bob stays on
    // his own, and owner's `secret` stays hidden from him.
    assert_eq!(
        links(&store, "oidc:bob"),
        vec![(LinkSource::Operator, BOB.to_string())]
    );
    absent(&bob, &secret);
    absent(&alice, &secret);

    // Refused forms see nothing owner can read, now that the writer has run.
    for (_, tok) in &refused_tokens {
        absent(tok, &secret);
        absent(tok, &app);
    }

    // Unlinked: disclosed, and never broader than nothing on this host.
    let (st, s) = common::tool(&q, &dave, "search_code", json!({"query": "func"}));
    assert_eq!(st, 200, "{s}");
    assert_eq!(s["complete"], false, "{s}");
    assert!(
        s.to_string()
            .contains("not linked to an account on this host"),
        "{s}"
    );
    assert_eq!(s["results"].as_array().map(Vec::len), Some(0), "{s}");
    for (sub, tok) in &refused_tokens {
        let (_, r) = common::tool(&q, tok, "search_code", json!({"query": "func"}));
        assert_eq!(shape(&r), shape(&s), "{sub}");
    }

    // Fail closed: a newer token whose claim turns upper case unlinks on
    // this very request, before the writer removes the stored link.
    let alice_upper = token("alice", t - 10, Some(json!(ALICE.to_uppercase())));
    absent(&alice_upper, &app);
    common::eventually(Duration::from_secs(10), "alice's IdP link removed", || {
        links(&store, "oidc:alice").is_empty().then_some(())
    });
    // The older canonical token cannot bring it back.
    absent(&alice, &app);
}

/// One account per principal per host (R134, design decision): an operator
/// link on the host is authoritative over the principal's own claim to
/// another account, whichever came first, and across a restart. Never the
/// union of the two accounts' grants.
#[test]
fn an_operator_link_on_the_host_overrides_the_principals_claim_in_either_order() {
    let stand = Stand::new();
    let app = json!({"repo": "fixtures/vendorer"});
    let secret = json!({"repo": "fixtures/edge"});
    let t = now_s();

    // Claim first: no operator link yet, bob claims owner's (free)
    // account and reads owner's `secret` through it.
    stand.configure("");
    let (d, q, _) = stand.start();
    let bob_old = stand.token("bob", t - 90, Some(json!(OWNER)));
    common::eventually(Duration::from_secs(10), "bob's IdP link committed", || {
        visible(&q, &bob_old, &secret).then_some(())
    });
    drop(d);
    assert_eq!(
        links(&stand.store(), "oidc:bob"),
        vec![(LinkSource::Idp, OWNER.to_string())]
    );

    // The operator then links bob to his own account, and dave to his
    // (dave's account reads nothing here). The config apply drops bob's
    // IdP link on the host, before any restart.
    stand.configure(&format!(
        r#"
[[principal]]
id = "oidc:bob"
links = {{ bbc = {{ id = "{BOB}" }} }}

[[principal]]
id = "oidc:dave"
links = {{ bbc = {{ id = "{DAVE}" }} }}
"#
    ));
    assert_eq!(
        links(&stand.store(), "oidc:bob"),
        vec![(LinkSource::Operator, BOB.to_string())]
    );
    // Dropped from the store by the apply, not only hidden by the reader.
    assert_eq!(idp_rows(&stand.data, "oidc:bob"), 0);

    // After the restart, a newer token of bob's still claiming owner, and
    // dave's (operator link first) claiming owner too: both refused
    // (OperatorOnHost), awaited on the conflict counter before the store
    // is read.
    let (_d, q, ops) = stand.start();
    let bob = stand.token("bob", t - 60, Some(json!(OWNER)));
    let dave = stand.token("dave", t - 60, Some(json!(OWNER)));
    assert!(visible(&q, &bob, &app));
    absent(&q, &bob, &secret);
    absent(&q, &dave, &secret);
    let alice = stand.token("alice", t - 60, Some(json!(ALICE)));
    common::eventually(
        Duration::from_secs(10),
        "alice's IdP link committed",
        || visible(&q, &alice, &app).then_some(()),
    );
    wait_conflicts(&ops, 2);
    let store = stand.store();
    assert_eq!(
        links(&store, "oidc:bob"),
        vec![(LinkSource::Operator, BOB.to_string())]
    );
    assert_eq!(
        links(&store, "oidc:dave"),
        vec![(LinkSource::Operator, DAVE.to_string())]
    );
    // bob reads bob's grants only; owner's `secret` stays hidden from both.
    assert!(visible(&q, &bob, &app));
    absent(&q, &bob, &secret);
    absent(&q, &bob_old, &secret);
    absent(&q, &dave, &secret);
    absent(&q, &dave, &app);
    assert_eq!(idp_rows(&stand.data, "oidc:bob"), 0);
    assert_eq!(idp_rows(&stand.data, "oidc:dave"), 0);
}
