//! Azure DevOps hosts in the daemon (design `p7-scm.md` §20, slice A8):
//! `check-config` refusals, `HostSync::from_config` for both kinds (no
//! network: transports are built, never dialed), and the in-process round
//! over a compact fake ADO (documented shapes, synthetic identities):
//! inventory → grants, `PermsUnreadable` → `unsynced` → back, and a
//! project change → an immediate empty snapshot.

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use lanternfish_daemon::config::Config;
use lanternfish_daemon::sync::{Adapter, HostSync};
use lanternfish_scm::cred::{IdentityRole, SecretRef};
use lanternfish_scm::host::BoxFut;
use lanternfish_scm::hosts::ado::auth::AdoCred;
use lanternfish_scm::hosts::ado::{
    AdoConfig, AdoHost, AdoIdentity, AdoTransports, SERVICES_ORIGIN, VSAEX_ORIGIN, VSSPS_ORIGIN,
};
use lanternfish_scm::http::{Request, Response, Transport, TransportError};
use lanternfish_scm::model::{
    HostId, IdentityId, LossReason, RepoKey, SnapshotScope, Subject, UnixMillis,
};
use lanternfish_scm::store::{RepoState, Store};

mod enrolled_link;
mod rename_stand;
#[path = "../../lanternfish-server/tests/support/ticks.rs"]
mod ticks;

const P: &str = "00000000-0000-0000-0001-000000000001";
const P2: &str = "00000000-0000-0000-0001-000000000002";
const R: &str = "00000000-0000-0000-0002-00000000000a";
const R2: &str = "00000000-0000-0000-0002-00000000000b";
const U1: &str = "00000000-0000-0000-0003-000000000001";
const U1D: &str = "Microsoft.IdentityModel.Claims.ClaimsIdentity;t\\u1@example.test";
const GD: &str = "Microsoft.TeamFoundation.Identity;S-1-9-0-0-1";

fn secret(dir: &Path, name: &str, body: &str) -> String {
    let p = dir.join(name);
    std::fs::write(&p, body).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    p.display().to_string()
}

fn cfg_text(dir: &Path, host: &str, extra_top: &str) -> String {
    format!(
        r#"
data_dir = "{data}"
roles = ["serve", "sync"]
{extra_top}
[serve]
listen = "127.0.0.1:0"

[auth]
mode = "static"
static_tokens = "{tokens}"

{host}

[[principal]]
id = "alice"
links = {{ ado = {{ id = "{U1}" }} }}
"#,
        data = dir.join("data").display(),
        tokens = secret(dir, "tokens.json", "{\"tokens\":[]}"),
    )
}

fn services_host(dir: &Path, cred_kind: &str, extra: &str) -> String {
    format!(
        r#"[[host]]
id = "ado"
kind = "ado_services"
base_url = "https://dev.azure.com/contoso-eng"
sync_identity = {{ cred_kind = "{cred_kind}", secret = "file:{pat}" }}
{extra}"#,
        pat = secret(dir, "pat", "patvalue0123456789\n"),
    )
}

fn check(text: &str) -> anyhow::Result<Config> {
    let c = Config::parse(text)?;
    c.validate()?;
    Ok(c)
}

fn refused(text: &str, needle: &str) {
    let e = check(text).expect_err("config should be refused");
    let msg = format!("{e:#}");
    assert!(msg.contains(needle), "expected {needle:?} in {msg:?}");
}

#[test]
fn services_and_server_configs_build() {
    let dir = tempfile::tempdir().unwrap();
    let c = check(&cfg_text(
        dir.path(),
        &services_host(dir.path(), "scoped_pat", ""),
        "",
    ))
    .unwrap();
    let hs = HostSync::from_config(&c, &c.hosts[0]).unwrap();
    assert!(matches!(hs.adapter, Adapter::Ado(_)));
    assert_eq!(hs.links, vec![U1.to_string()]);
    assert!(hs.budget().is_ok());

    let server = format!(
        r#"[[host]]
id = "ado"
kind = "ado_server"
base_url = "https://ado.example.test/tfs/DefaultCollection"
sync_identity = {{ cred_kind = "pat", secret = "file:{pat}" }}
ado = {{ server_access_levels = "operator_attests_basic" }}
"#,
        pat = secret(dir.path(), "pat2", "patvalue0123456789\n"),
    );
    let c = check(&cfg_text(dir.path(), &server, "")).unwrap();
    HostSync::from_config(&c, &c.hosts[0]).unwrap();
}

#[test]
fn refusals() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let with = |cred: &str, extra: &str| cfg_text(d, &services_host(d, cred, extra), "");
    refused(&with("pat", ""), "scoped_pat");
    refused(&with("global_pat", ""), "2027-01-27");
    refused(&with("oauth", ""), "removal");
    refused(&with("ntlm", ""), "out of scope");
    refused(&with("entra_managed_identity", ""), "managed identity");
    refused(&with("entra_sp_cert", ""), "A-M8");
    // Entra tokens expire, and the reconciler holds one static git
    // credential: refused in the daemon until a refreshing source exists.
    refused(
        &with(
            "entra_sp_secret",
            r#"ado = { tenant_id = "00000000-0000-0000-0000-0000000000a1", client_id = "00000000-0000-0000-0000-0000000000c1" }"#,
        ),
        "refreshing",
    );
    refused(&with("entra_sp_federated", ""), "refreshing");
    refused(
        &with(
            "scoped_pat",
            r#"ado = { server_access_levels = "operator_attests_basic" }"#,
        ),
        "Server",
    );
    // Wrong origin for Services.
    let bad = services_host(d, "scoped_pat", "").replace(
        "https://dev.azure.com/contoso-eng",
        "https://evil.example.test/contoso-eng",
    );
    refused(&cfg_text(d, &bad, ""), "base_url");
    // Webhooks need an https receiver (basic auth).
    let hooks = services_host(d, "scoped_pat", "webhooks = true");
    refused(
        &cfg_text(
            d,
            &hooks,
            "[receiver]\nlisten = \"127.0.0.1:9\"\npublic_base_url = \"http://lf.example.test\"\n",
        ),
        "https receiver",
    );
    check(&cfg_text(
        d,
        &hooks,
        "[receiver]\nlisten = \"127.0.0.1:9\"\npublic_base_url = \"https://lf.example.test\"\n",
    ))
    .unwrap();
    // Links are lowercase storage-key GUIDs.
    let t = with("scoped_pat", "").replace(U1, "alice-login");
    refused(&t, "storage key");
    let t = with("scoped_pat", "").replace(U1, "00000000-0000-0000-0003-00000000000A");
    refused(&t, "storage key");
    // Server: http, bad declaration, Entra.
    let server = |base: &str, cred: &str, ado: &str| {
        format!(
            r#"[[host]]
id = "ado"
kind = "ado_server"
base_url = "{base}"
sync_identity = {{ cred_kind = "{cred}", secret = "file:{pat}" }}
{ado}
"#,
            pat = secret(d, "pat3", "patvalue0123456789\n"),
        )
    };
    let coll = "https://ado.example.test/tfs/DefaultCollection";
    refused(
        &cfg_text(
            d,
            &server("http://ado.example.test/tfs/DefaultCollection", "pat", ""),
            "",
        ),
        "https",
    );
    refused(
        &cfg_text(
            d,
            &server(coll, "pat", r#"ado = { server_access_levels = "yes" }"#),
            "",
        ),
        "operator_attests_basic",
    );
    refused(
        &cfg_text(d, &server(coll, "entra_sp_secret", ""), ""),
        "Services-only",
    );
    // Undeclared access levels are accepted (no account grants, disclosed).
    check(&cfg_text(d, &server(coll, "pat", ""), "")).unwrap();
}

// ---- in-process round ---------------------------------------------------

#[derive(Debug)]
struct State {
    repo_project: String,
    acl_status: u16,
    /// Body of a non-200 ACL answer (`{}` when `None`).
    acl_body: Option<String>,
    /// `Retry-After` on every ACL answer (a 429, or a delayed 200).
    acl_retry_after: Option<String>,
    /// ACL Query requests seen.
    acl_calls: usize,
    /// Extra headers on every ACL answer.
    acl_headers: Vec<(String, String)>,
    /// The security-namespaces read answers 401 TF400813.
    ns_refused: bool,
    /// Repo `R`'s name (R61 B2: a rename between listings).
    repo_name: String,
    /// Repo `R2` exists, in `R`'s first project under `R`'s first name.
    recreated: bool,
    /// The per-project repo listing answers 500 (the listing fails).
    repos_fail: bool,
}

#[derive(Debug)]
struct Fake {
    origin: String,
    s: Arc<Mutex<State>>,
}

fn ok(v: serde_json::Value) -> Response {
    Response {
        status: 200,
        headers: vec![("content-type".into(), "application/json".into())],
        body: serde_json::to_vec(&v).unwrap(),
    }
}
fn list(v: Vec<serde_json::Value>) -> Response {
    ok(serde_json::json!({"count": v.len(), "value": v}))
}

impl Fake {
    fn answer(&self, req: &Request) -> Response {
        let mut s = self.s.lock().unwrap();
        if req.path_and_query.contains("/_apis/accesscontrollists/") {
            s.acl_calls += 1;
        }
        let mut r = self.answer_inner(&s, req);
        if req.path_and_query.contains("/_apis/accesscontrollists/") {
            if let Some(ra) = &s.acl_retry_after {
                r.headers.push(("retry-after".into(), ra.clone()));
            }
            r.headers.extend(s.acl_headers.iter().cloned());
        }
        r
    }

    fn answer_inner(&self, s: &State, req: &Request) -> Response {
        let (path, q) = req.path_and_query.split_once('?').unwrap();
        let path = path.strip_prefix("/contoso-eng").unwrap();
        let pname = |p: &str| if p == P { "Fabrikam" } else { "Other" };
        // Get Repository by GUID (R61 B2's location check).
        if let Some(g) = path.strip_prefix("/_apis/git/repositories/") {
            let row = |id: &str, name: &str, p: &str| {
                serde_json::json!({"id": id, "name": name,
                    "project": {"id": p, "name": pname(p), "state": "wellFormed"}})
            };
            return match g {
                R => ok(row(R, &s.repo_name, &s.repo_project)),
                R2 if s.recreated => ok(row(R2, "repo-a", P)),
                _ => Response {
                    status: 404,
                    headers: vec![],
                    body: br#"{"message":"TF401019: The Git repository does not exist."}"#.to_vec(),
                },
            };
        }
        if path == "/_apis/projects" {
            let skip: usize = q
                .split('&')
                .find_map(|kv| kv.strip_prefix("$skip="))
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            return list(
                vec![
                serde_json::json!({"id": P, "name": "Fabrikam", "state": "wellFormed", "visibility": "private"}),
                serde_json::json!({"id": P2, "name": "Other", "state": "wellFormed", "visibility": "private"}),
            ]
                .into_iter()
                .skip(skip)
                .collect(),
            );
        }
        if let Some(p) = path
            .strip_suffix("/_apis/git/repositories")
            .and_then(|p| p.strip_prefix('/'))
        {
            if s.repos_fail {
                return Response {
                    status: 500,
                    headers: vec![],
                    body: b"{}".to_vec(),
                };
            }
            let mut repos = if p == s.repo_project {
                vec![serde_json::json!({"id": R, "name": s.repo_name,
                    "project": {"id": p, "name": pname(p), "state": "wellFormed"}})]
            } else {
                vec![]
            };
            if s.recreated && p == P {
                repos.push(serde_json::json!({"id": R2, "name": "repo-a",
                    "project": {"id": p, "name": pname(p), "state": "wellFormed"}}));
            }
            return list(repos);
        }
        if let Some(ns) = path.strip_prefix("/_apis/securitynamespaces/") {
            if s.ns_refused {
                return Response {
                    status: 401,
                    headers: vec![],
                    body: br#"{"message":"TF400813: The user 'x' is not authorized to access this resource."}"#.to_vec(),
                };
            }
            let bit = if ns.starts_with("2e9eb7ed") { 2 } else { 1 };
            let name = if ns.starts_with("2e9eb7ed") {
                "GenericRead"
            } else {
                "GENERIC_READ"
            };
            return list(vec![serde_json::json!({"namespaceId": ns,
                "actions": [{"bit": bit, "name": name}]})]);
        }
        if let Some(ns) = path.strip_prefix("/_apis/accesscontrollists/") {
            if s.acl_status != 200 {
                return Response {
                    status: s.acl_status,
                    headers: vec![],
                    body: s.acl_body.clone().unwrap_or("{}".into()).into_bytes(),
                };
            }
            if q.starts_with("token=repoV2&") {
                return list(vec![]);
            }
            if q.contains("descriptors=") {
                // The host path: the linked user's effective bits at the
                // project token (none of its own, no Deny).
                let token = if ns.starts_with("2e9eb7ed") {
                    format!("repoV2/{}", s.repo_project)
                } else {
                    format!(
                        "$PROJECT:vstfs:///Classification/TeamProject/{}",
                        s.repo_project
                    )
                };
                return list(vec![
                    serde_json::json!({"token": token, "inheritPermissions": true,
                    "includeExtendedInfo": true,
                    "acesDictionary": {U1D: {"descriptor": U1D, "allow": 0, "deny": 0,
                        "extendedInfo": {"effectiveAllow": 0, "effectiveDeny": 0}}}}),
                ]);
            }
            let (token, allow) = if ns.starts_with("2e9eb7ed") {
                (format!("repoV2/{}", s.repo_project), 2)
            } else {
                (
                    format!(
                        "$PROJECT:vstfs:///Classification/TeamProject/{}",
                        s.repo_project
                    ),
                    1,
                )
            };
            return list(vec![
                serde_json::json!({"token": token, "inheritPermissions": true,
                "acesDictionary": {GD: {"descriptor": GD, "allow": allow, "deny": 0}}}),
            ]);
        }
        if path == "/_apis/identities" {
            let user = serde_json::json!({"id": U1, "descriptor": U1D, "isActive": true,
                "subjectDescriptor": "aad.u1", "members": []});
            if q.starts_with("identityIds=") {
                return list(vec![user]);
            }
            if q.contains("queryMembership=expandedDown") {
                return list(vec![
                    serde_json::json!({"id": "00000000-0000-0000-0004-000000000001",
                    "descriptor": GD, "isActive": true, "isContainer": true,
                    "subjectDescriptor": "vssgp.g1", "members": [U1D]}),
                ]);
            }
            let mut out = vec![];
            if q.contains("S-1-9-0-0-1") {
                out.push(
                    serde_json::json!({"id": "00000000-0000-0000-0004-000000000001",
                    "descriptor": GD, "isActive": true, "isContainer": true,
                    "subjectDescriptor": "vssgp.g1", "members": []}),
                );
            }
            if q.contains("u1%40example.test") {
                out.push(user);
            }
            return list(out);
        }
        if path == "/_apis/userentitlements" {
            return ok(serde_json::json!({"items": [{"id": U1, "accessLevel":
                {"accountLicenseType": "express", "licensingSource": "account", "status": "active"}}],
                "continuationToken": null}));
        }
        Response {
            status: 599,
            headers: vec![],
            body: vec![],
        }
    }
}

impl Transport for Fake {
    fn origin(&self) -> &str {
        &self.origin
    }
    fn send<'a>(&'a self, req: Request) -> BoxFut<'a, Result<Response, TransportError>> {
        let r = self.answer(&req);
        Box::pin(std::future::ready(Ok(r)))
    }
}

fn current_snapshot_of(store: &Store) -> Option<lanternfish_scm::store::StoredSnapshot> {
    let key = RepoKey::new(
        HostId::new("ado").unwrap(),
        lanternfish_scm::model::HostRepoId::new(R).unwrap(),
    );
    store
        .current_snapshot(&SnapshotScope::Repo { repo: key })
        .unwrap()
}

fn current_accounts(store: &Store) -> (BTreeSet<String>, bool, Vec<LossReason>) {
    let key = RepoKey::new(
        HostId::new("ado").unwrap(),
        lanternfish_scm::model::HostRepoId::new(R).unwrap(),
    );
    let s = store
        .current_snapshot(&SnapshotScope::Repo { repo: key })
        .unwrap()
        .expect("a snapshot");
    let a = s
        .grants
        .iter()
        .filter_map(|g| match &g.subject {
            Subject::Account(a) => Some(a.clone()),
            _ => None,
        })
        .collect();
    (a, s.complete, s.lossy)
}

struct Rig {
    _dir: tempfile::TempDir,
    store_path: std::path::PathBuf,
    hs: HostSync,
    state: Arc<Mutex<State>>,
    store: Store,
    keys: Vec<RepoKey>,
    unlisted: BTreeSet<RepoKey>,
}

impl Rig {
    fn host(&self) -> &AdoHost {
        let Adapter::Ado(h) = &self.hs.adapter else {
            unreachable!()
        };
        h
    }
    fn round(&mut self) {
        self.round_with(&AtomicBool::new(false));
    }
    /// One round as `sync::run_host` runs it: the listing first (a
    /// snapshot's visibility is no fresher than the listing it comes from,
    /// F1), then the permission round.
    fn round_with(&mut self, stop: &AtomicBool) {
        if !stop.load(std::sync::atomic::Ordering::SeqCst) {
            // Rounds are minutes apart in the daemon: never in the
            // millisecond of the previous round's reset (a tie is withheld,
            // F4).
            std::thread::sleep(std::time::Duration::from_millis(2));
            let _ = lanternfish_daemon::engine::inventory(
                &mut self.store,
                &self.hs,
                UnixMillis::now(),
                &mut self.unlisted,
            )
            .unwrap();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let mut budget = self.hs.budget().unwrap();
        let Adapter::Ado(h) = &self.hs.adapter else {
            unreachable!()
        };
        lanternfish_daemon::ado::round(&mut self.store, &self.hs, h, true, &mut budget, stop)
            .unwrap();
    }
}

fn rig() -> Rig {
    rig_git(|_| None)
}

/// [`rig`] with the git options `git` gives for the rig's directory
/// (`None`: the config's).
fn rig_git(git: impl FnOnce(&Path) -> Option<lanternfish_scm::gitx::GitOptions>) -> Rig {
    rig_full(git, |t| t).0
}

/// [`rig_git`] over the config text edited by `edit`; also returns the
/// config.
fn rig_full(
    git: impl FnOnce(&Path) -> Option<lanternfish_scm::gitx::GitOptions>,
    edit: impl FnOnce(String) -> String,
) -> (Rig, Config) {
    let dir = tempfile::tempdir().unwrap();
    let c = check(&edit(cfg_text(
        dir.path(),
        &services_host(dir.path(), "scoped_pat", ""),
        "",
    )))
    .unwrap();
    let mut hs = HostSync::from_config(&c, &c.hosts[0]).unwrap();
    let state = Arc::new(Mutex::new(State {
        repo_project: P.into(),
        acl_status: 200,
        acl_body: None,
        acl_retry_after: None,
        acl_calls: 0,
        acl_headers: Vec::new(),
        ns_refused: false,
        repo_name: "repo-a".into(),
        recreated: false,
        repos_fail: false,
    }));
    let fake = |o: &str| -> Arc<dyn Transport> {
        Arc::new(Fake {
            origin: o.into(),
            s: state.clone(),
        })
    };
    let pat = dir.path().join("pat");
    let host = AdoHost::new(
        HostId::new("ado").unwrap(),
        AdoConfig::services("contoso-eng"),
        AdoTransports {
            core: fake(SERVICES_ORIGIN),
            login: None,
            imds: None,
            vssps: Some(fake(VSSPS_ORIGIN)),
            vsaex: Some(fake(VSAEX_ORIGIN)),
        },
        [(
            IdentityId("sync".into()),
            AdoIdentity {
                role: IdentityRole::Sync,
                cred: AdoCred::Pat {
                    secret: SecretRef::File(pat),
                },
            },
        )]
        .into(),
    )
    .unwrap();
    match git(dir.path()) {
        Some(g) => hs = HostSync::ado(&c, &c.hosts[0], host, hs.cred.clone(), g).unwrap(),
        None => hs.adapter = Adapter::Ado(Box::new(host)),
    }
    std::fs::create_dir_all(dir.path().join("data")).unwrap();
    let store_path = dir.path().join("data/state.sqlite");
    let mut store = Store::open(&store_path).unwrap();
    lanternfish_daemon::identity::apply(
        &mut store,
        &c,
        &lanternfish_daemon::identity::NoResolver,
        UnixMillis::now(),
    )
    .unwrap();
    let mut unlisted = BTreeSet::new();
    let now = UnixMillis::now();
    let keys = lanternfish_daemon::engine::inventory(&mut store, &hs, now, &mut unlisted)
        .unwrap()
        .expect("listing");
    assert_eq!(keys.len(), 1);
    (
        Rig {
            _dir: dir,
            store_path,
            hs,
            state,
            store,
            keys,
            unlisted,
        },
        c,
    )
}

/// R124 B1: an enrolled link (`principal add`, a store row, not in the
/// config) is evaluated by the real round: alice's config link is removed
/// and the same account is enrolled instead. The repo sweep grants it, and
/// the complete sweep that evaluated it gives it a user snapshot (so the
/// view stops saying "not yet probed"). A revoked enrolled link is neither
/// evaluated nor given a snapshot.
#[test]
fn r124_enrolled_links_are_evaluated_and_probed() {
    const GONE: &str = "00000000-0000-0000-0003-0000000000ff";
    let (mut rig, c) = rig_full(
        |_| None,
        |t| {
            t.replace(
                &format!(
                    "[[principal]]\nid = \"alice\"\nlinks = {{ ado = {{ id = \"{U1}\" }} }}\n"
                ),
                "",
            )
        },
    );
    assert!(c.principals.is_empty());
    enrolled_link::enroll(&mut rig.store, &c, "alice", "ado", U1);
    enrolled_link::enroll(&mut rig.store, &c, "gone", "ado", GONE);
    enrolled_link::revoke(&mut rig.store, &c, "gone");
    rig.round();
    let (a, complete, lossy) = current_accounts(&rig.store);
    assert_eq!(a, BTreeSet::from([U1.to_string()]), "{lossy:?}");
    assert!(complete, "{lossy:?}");
    let s = enrolled_link::user_snap(&rig.store, "ado", U1).expect("alice was not probed");
    assert!(s.complete && s.grants.is_empty());
    assert!(
        enrolled_link::user_snap(&rig.store, "ado", GONE).is_none(),
        "a revoked enrolled link was probed"
    );
    assert!(enrolled_link::probed(&rig.store, "alice", "ado"));
}

/// A round cut short (the shutdown flag) gives no account a user
/// snapshot: what it did not evaluate stays "not yet probed".
#[test]
fn ado_cut_short_round_probes_no_account() {
    let mut rig = rig();
    let stop = AtomicBool::new(true);
    rig.round_with(&stop);
    assert!(enrolled_link::user_snap(&rig.store, "ado", U1).is_none());
    rig.round();
    assert!(enrolled_link::user_snap(&rig.store, "ado", U1).is_some());
}

#[test]
fn round_grants_unsyncs_and_resets_on_project_change() {
    let mut rig = rig();
    let state = rig.state.clone();
    let keys = rig.keys.clone();
    rig.round();
    let (a, complete, lossy) = current_accounts(&rig.store);
    assert_eq!(a, BTreeSet::from([U1.to_string()]), "{lossy:?}");
    assert!(complete, "{lossy:?}");

    // ACLs unreadable: the repo goes unsynced (denied, disclosed) ...
    state.lock().unwrap().acl_status = 403;
    rig.round();
    let rec = rig.store.repo(&keys[0]).unwrap().unwrap();
    assert_eq!(rec.state, RepoState::Unsynced);
    // ... and comes back once they are readable again.
    state.lock().unwrap().acl_status = 200;
    rig.round();
    assert_eq!(
        rig.store.repo(&keys[0]).unwrap().unwrap().state,
        RepoState::Active
    );
    assert_eq!(
        current_accounts(&rig.store).0,
        BTreeSet::from([U1.to_string()])
    );

    // ADO's usual answer to a narrowed PAT: a 401 with a TF400813 body.
    // Unsynced at once, not a credential failure that keeps old grants.
    {
        let mut s = state.lock().unwrap();
        s.acl_status = 401;
        s.acl_body = Some(
            r#"{"message":"TF400813: The user 'x' is not authorized to access this resource."}"#
                .into(),
        );
    }
    rig.round();
    assert_eq!(
        rig.store.repo(&keys[0]).unwrap().unwrap().state,
        RepoState::Unsynced
    );
    {
        let mut s = state.lock().unwrap();
        s.acl_status = 200;
        s.acl_body = None;
    }
    rig.round();
    assert_eq!(
        rig.store.repo(&keys[0]).unwrap().unwrap().state,
        RepoState::Active
    );

    // Transfer to another project: denied at once, before any sweep.
    state.lock().unwrap().repo_project = P2.into();
    let before = lanternfish_daemon::ado::project_segments(&rig.store, &rig.hs).unwrap();
    lanternfish_daemon::engine::inventory(
        &mut rig.store,
        &rig.hs,
        UnixMillis::now(),
        &mut rig.unlisted,
    )
    .unwrap()
    .expect("listing");
    assert_eq!(
        lanternfish_daemon::ado::reset_moved(&mut rig.store, &rig.hs, &before).unwrap(),
        1
    );
    let (a, complete, lossy) = current_accounts(&rig.store);
    assert!(a.is_empty() && !complete);
    assert!(lossy.contains(&LossReason::Other(
        lanternfish_daemon::ado::LOSS_PROJECT_CHANGED.into()
    )));
    // The next sweep re-derives it from the new project's ACL.
    rig.round();
    assert_eq!(
        current_accounts(&rig.store).0,
        BTreeSet::from([U1.to_string()])
    );
}

/// A blocked identity (429 TF400733): the round waits out `Retry-After`,
/// tries the repo a bounded number of times, then stops calling; nothing
/// is committed and the repo keeps its state.
#[test]
fn round_stops_calling_a_blocked_host() {
    let mut rig = rig();
    {
        let mut s = rig.state.lock().unwrap();
        s.acl_status = 429;
        s.acl_body = Some(r#"{"message":"TF400733: The request has been canceled"}"#.into());
        s.acl_retry_after = Some("0".into());
    }
    let state_before = rig.store.repo(&rig.keys[0]).unwrap().unwrap().state;
    let t0 = std::time::Instant::now();
    rig.round();
    let calls = rig.state.lock().unwrap().acl_calls;
    // One blocked ACL call per attempt, three attempts, each after a
    // pause of at least a second (`Retry-After: 0` cannot spin).
    assert_eq!(calls, 3);
    assert!(t0.elapsed() >= std::time::Duration::from_secs(2));
    assert!(current_snapshot_of(&rig.store).is_none());
    assert_eq!(
        rig.store.repo(&rig.keys[0]).unwrap().unwrap().state,
        state_before
    );
    // Nothing more goes out while the host keeps blocking.
    assert!(rig.host().perm_paused_for().is_some());
}

/// A delayed 200 (`Retry-After` on a success): the repo in hand finishes
/// (ADO's delay already slows it), the pause is recorded for the next repo
/// and charged to the budget, and the round completes.
#[test]
fn round_waits_out_delayed_answers_and_completes() {
    let mut rig = rig();
    rig.state.lock().unwrap().acl_retry_after = Some("0.05".into());
    let t0 = std::time::Instant::now();
    rig.round();
    let calls = rig.state.lock().unwrap().acl_calls;
    // Root, project (Git and Project namespaces) and the two host-path
    // queries: five ACL calls, none repeated; the budget waited out the
    // delay before charging them.
    assert_eq!(calls, 5);
    assert!(t0.elapsed() >= std::time::Duration::from_millis(50));
    let (a, complete, lossy) = current_accounts(&rig.store);
    assert_eq!(a, BTreeSet::from([U1.to_string()]), "{lossy:?}");
    assert!(complete, "{lossy:?}");
}

/// Untrusted rate headers (a tiny learned limit, a huge cost) cannot make
/// the round fail, and so cannot stop the host's sync loop.
#[test]
fn hostile_rate_headers_do_not_break_the_round() {
    for h in [("x-ratelimit-limit", "0.01"), ("x-ratelimit-cost", "199")] {
        let mut rig = rig();
        rig.state.lock().unwrap().acl_headers = vec![(h.0.into(), h.1.into())];
        rig.round();
        rig.round();
        let (a, complete, lossy) = current_accounts(&rig.store);
        assert_eq!(a, BTreeSet::from([U1.to_string()]), "{h:?} {lossy:?}");
        assert!(complete, "{h:?} {lossy:?}");
    }
}

/// A narrowed PAT after a restart: the first permission read of the
/// process (the namespace bits) answers 401 TF400813. The repo goes
/// unsynced, it is not counted as a credential failure that keeps grants.
#[test]
fn refused_namespace_read_on_a_fresh_start_unsyncs() {
    let mut rig = rig();
    rig.state.lock().unwrap().ns_refused = true;
    rig.round();
    assert_eq!(
        rig.store.repo(&rig.keys[0]).unwrap().unwrap().state,
        RepoState::Unsynced
    );
    rig.state.lock().unwrap().ns_refused = false;
    rig.round();
    assert_eq!(
        rig.store.repo(&rig.keys[0]).unwrap().unwrap().state,
        RepoState::Active
    );
    assert_eq!(
        current_accounts(&rig.store).0,
        BTreeSet::from([U1.to_string()])
    );
}

// ---- the stop flag ------------------------------------------------------

/// `stop` already set at entry: no REST call goes out, nothing is
/// committed, the repo keeps its state.
#[test]
fn stop_set_at_entry_issues_no_call() {
    let mut rig = rig();
    let before = rig.store.repo(&rig.keys[0]).unwrap().unwrap().state;
    rig.round_with(&AtomicBool::new(true));
    assert_eq!(rig.state.lock().unwrap().acl_calls, 0);
    assert!(current_snapshot_of(&rig.store).is_none());
    assert_eq!(rig.store.repo(&rig.keys[0]).unwrap().unwrap().state, before);
}

/// `stop` set while the round waits out a long `Retry-After`: it returns
/// within a second or so (it used to sleep the whole pause, up to 60 s a
/// wait), makes no further call, and leaves the previous snapshot as it
/// was: not finished, not cleared, not widened.
#[test]
fn stop_during_a_throttle_pause_returns_promptly_and_keeps_grants() {
    let mut rig = rig();
    rig.round();
    let (accounts, complete, lossy) = current_accounts(&rig.store);
    assert_eq!(accounts, BTreeSet::from([U1.to_string()]), "{lossy:?}");
    assert!(complete);
    let as_of = current_snapshot_of(&rig.store).unwrap().as_of;
    let state_before = rig.store.repo(&rig.keys[0]).unwrap().unwrap().state;
    let calls_before = {
        let mut s = rig.state.lock().unwrap();
        s.acl_status = 429;
        s.acl_body = Some(r#"{"message":"TF400733: The request has been canceled"}"#.into());
        s.acl_retry_after = Some("120".into());
        s.acl_calls
    };

    let stop = AtomicBool::new(false);
    let state = rig.state.clone();
    let whole = ticks::Ticks::start();
    let stopped_at = std::thread::scope(|sc| {
        let stopper = sc.spawn(|| {
            // Stop once the throttled call has been made, a little later so
            // that the round is in its pause.
            let give_up = std::time::Instant::now() + std::time::Duration::from_secs(60);
            while state.lock().unwrap().acl_calls == calls_before {
                assert!(std::time::Instant::now() < give_up, "no throttled call");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            std::thread::sleep(std::time::Duration::from_millis(300));
            stop.store(true, Ordering::SeqCst);
            ticks::Ticks::start()
        });
        rig.round_with(&stop);
        stopper.join().unwrap()
    });
    // A round that looks at the flag every 100 ms ends at once; one that
    // ignores it sleeps out the pause (`Retry-After`, clamped to 60 s), and
    // one that looks seldom sleeps on for most of its interval. The limit is
    // twenty times the interval, counted as the machine gives it to this
    // process; `ado.rs`'s own test pins the interval without a clock.
    let took = stopped_at.elapsed();
    assert!(
        took < std::time::Duration::from_secs(2),
        "round ignored the stop flag for {took:?}"
    );
    // The whole round, so that time lost before the stop shows too.
    let took = whole.elapsed();
    assert!(
        took < std::time::Duration::from_secs(3),
        "the stopped round took {took:?}"
    );
    // One blocked call, then the pause; no second attempt after the stop.
    assert_eq!(rig.state.lock().unwrap().acl_calls, calls_before + 1);
    let snap = current_snapshot_of(&rig.store).unwrap();
    assert_eq!(
        snap.as_of, as_of,
        "a stopped round must not replace the snapshot"
    );
    let (accounts, complete_after, _) = current_accounts(&rig.store);
    assert_eq!(accounts, BTreeSet::from([U1.to_string()]));
    assert_eq!(complete_after, complete);
    assert_eq!(
        rig.store.repo(&rig.keys[0]).unwrap().unwrap().state,
        state_before
    );
}

/// Never set: the same blocked host behaves as before (the existing
/// `round_stops_calling_a_blocked_host` also covers this); here the flag
/// is only a bystander.
#[test]
fn an_unset_stop_flag_changes_nothing() {
    let mut rig = rig();
    let stop = AtomicBool::new(false);
    rig.round_with(&stop);
    let (a, complete, lossy) = current_accounts(&rig.store);
    assert_eq!(a, BTreeSet::from([U1.to_string()]), "{lossy:?}");
    assert!(complete, "{lossy:?}");
    assert!(!stop.load(Ordering::SeqCst));
}

// ---- R61 B2: the clone URL still names the repository -------------------

fn rkey(guid: &str) -> RepoKey {
    RepoKey::new(
        HostId::new("ado").unwrap(),
        lanternfish_scm::model::HostRepoId::new(guid).unwrap(),
    )
}

/// R61 B2 (two states). Azure DevOps keys repos by GUID and clones by
/// project and repo name (`.../Fabrikam/_git/repo-a`).
///
/// State 1: repo `R` is `Fabrikam/repo-a`, alice reads it, and its `main`
/// is fetched.
/// State 2, before any listing succeeds: `R` is renamed to `repo-a-old`
/// and a new repo `R2` is created as `repo-a`. A fetch of `R` from its
/// stored clone URL then reaches `R2`'s repository.
///
/// `R` must never take `R2`'s refs, and nothing of `R2` may reach alice.
#[test]
fn ado_renamed_repo_never_fetches_the_repo_now_at_its_old_name() {
    let root = tempfile::tempdir().unwrap();
    let r = root.path();
    let rig = rig_git(|d| {
        Some(rename_stand::via_local_remotes(
            d,
            r,
            lanternfish_scm::hosts::ado::SERVICES_ORIGIN,
        ))
    });
    let old = "contoso-eng/Fabrikam/_git/repo-a";
    let first = rename_stand::bare_with(r, old, "lft_ado_r");

    // State 1: fetched and swept; alice (U1) reads R.
    rename_stand::one_round(&rig.hs, &rig.store_path);
    assert_eq!(
        rename_stand::main_tip(&rig.store, &rkey(R)).as_deref(),
        Some(first.as_str())
    );
    assert_eq!(
        current_accounts(&rig.store).0,
        BTreeSet::from([U1.to_string()])
    );

    // State 2: rename R, create R2 under R's old name; the listing fails.
    {
        let mut s = rig.state.lock().unwrap();
        s.repo_name = "repo-a-old".into();
        s.recreated = true;
        s.repos_fail = true;
    }
    let renamed = "contoso-eng/Fabrikam/_git/repo-a-old";
    rename_stand::rename(r, old, renamed);
    // R also moves on under its new name (seen once the listing stores it).
    let later = rename_stand::bare_with(r, renamed, "lft_ado_r_b");
    let other = rename_stand::bare_with(r, old, "lft_ado_r2");
    assert_ne!(other, first);
    rename_stand::make_due(&rig.store_path, &[rkey(R)]);
    rename_stand::one_round(&rig.hs, &rig.store_path);
    assert_eq!(
        rename_stand::main_tip(&rig.store, &rkey(R)).as_deref(),
        Some(first.as_str()),
        "LEAK: R fetched R2's repository from its old name"
    );
    assert!(rename_stand::holds_no(&rig.store, &rkey(R), &other));
    assert!(rig.store.repo(&rkey(R2)).unwrap().is_none());

    // Recovery, and the control that this path fetches at all: the next
    // listing stores R's new name, and R fetches its own new commit.
    rig.state.lock().unwrap().repos_fail = false;
    rename_stand::make_due(&rig.store_path, &[rkey(R)]);
    rename_stand::one_round(&rig.hs, &rig.store_path);
    assert_eq!(
        rename_stand::main_tip(&rig.store, &rkey(R)).as_deref(),
        Some(later.as_str())
    );
    assert!(rename_stand::holds_no(&rig.store, &rkey(R), &other));
}
