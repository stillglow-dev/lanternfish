//! Azure DevOps adapter (Services and Server) against replayed responses.
//!
//! No network: every exchange goes through the strict `ReplayTransport`,
//! whose origins are the fixed Services origins or a synthetic Server
//! origin; nothing is ever dialed. Bodies follow the **documented shapes**
//! of the REST reference pages (Projects - List, Repositories - List / Get,
//! Refs - List, Pull Requests - Get Pull Requests, the Entra and IMDS token
//! answers). They are synthesized, not captured: every id is a
//! zero-prefixed GUID and every name is synthetic. The unsupported
//! api-version body is **inferred** (`VssVersionOutOfRangeException`).

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use common::{all_repos, block_on};
use lanternfish_scm::cred::{CredKind, CredentialRecord, IdentityRole, SecretRef};
use lanternfish_scm::error::{BucketId, ErrorClass, HostError};
use lanternfish_scm::host::{CodeHost, Delivery, Hint, Identity, Op};
use lanternfish_scm::hosts::ado::auth::AdoCred;
use lanternfish_scm::hosts::ado::{
    AdoConfig, AdoFlavor, AdoHost, AdoIdentity, AdoTransports, ApiVersion, IMDS_ORIGIN,
    LOGIN_ORIGIN, REST_TIMEOUT, SERVICES_ORIGIN,
};
use lanternfish_scm::http::{Method, ReplayKey, ReplayTransport, Response};
use lanternfish_scm::model::{
    HostId, HostRepoId, IdentityId, RepoEvent, RepoKey, RepoMeta, UnixMillis, Visibility,
};

const ORG: &str = "contoso-eng";
const SERVER_ORIGIN: &str = "http://ado.example.test:8080";
const COLLECTION: &str = "/tfs/DefaultCollection";
const PAT: &str = "patvalue0123456789";
const TENANT: &str = "00000000-0000-0000-0000-0000000000a1";
const CLIENT: &str = "00000000-0000-0000-0000-0000000000c1";

const P1: &str = "00000000-0000-0000-0001-000000000001";
const P2: &str = "00000000-0000-0000-0001-000000000002";
const P3: &str = "00000000-0000-0000-0001-000000000003";
const R_A: &str = "00000000-0000-0000-0002-00000000000a";
const R_B: &str = "00000000-0000-0000-0002-00000000000b";
const R_C: &str = "00000000-0000-0000-0002-00000000000c";
const R_D: &str = "00000000-0000-0000-0002-00000000000d";
const R_E: &str = "00000000-0000-0000-0002-00000000000e";

fn json(status: u16, v: serde_json::Value) -> Response {
    Response {
        status,
        headers: vec![],
        body: serde_json::to_vec(&v).unwrap(),
    }
}

fn with_headers(mut r: Response, h: &[(&str, &str)]) -> Response {
    r.headers
        .extend(h.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    r
}

fn get(path: &str) -> ReplayKey {
    ReplayKey {
        method: Method::Get,
        path_and_query: path.into(),
        sudo: None,
    }
}

fn project(id: &str, name: &str, vis: &str) -> serde_json::Value {
    serde_json::json!({"id": id, "name": name, "state": "wellFormed", "visibility": vis,
        "url": "https://evil.example.test/_apis/projects/x"})
}

fn repo(
    id: &str,
    name: &str,
    pid: &str,
    pname: &str,
    extra: serde_json::Value,
) -> serde_json::Value {
    let mut v = serde_json::json!({
        "id": id, "name": name,
        "project": {"id": pid, "name": pname, "state": "wellFormed"},
        "defaultBranch": "refs/heads/main",
        "remoteUrl": "https://evil.example.test/steal",
        "_links": {"web": {"href": "https://evil.example.test/"}},
    });
    for (k, x) in extra.as_object().unwrap() {
        v[k] = x.clone();
    }
    v
}

fn list(items: Vec<serde_json::Value>) -> Response {
    json(
        200,
        serde_json::json!({"count": items.len(), "value": items}),
    )
}

/// `{prefix}/_apis/projects?...` with the adapter's exact query order.
fn projects_path(prefix: &str, top: u32, skip: usize, ver: &str) -> String {
    format!(
        "{prefix}/_apis/projects?stateFilter=wellFormed&$top={top}&$skip={skip}&api-version={ver}"
    )
}

fn repos_path(prefix: &str, pid: &str, ver: &str) -> String {
    format!("{prefix}/{pid}/_apis/git/repositories?includeHidden=true&api-version={ver}")
}

/// The standard Services stand: three projects over three overlapping
/// pages (page_limit 2), repos covering every lifecycle case.
fn services_stand(t: &mut ReplayTransport) {
    let pre = format!("/{ORG}");
    let p1 = project(P1, "Fabrikam Fiber", "public");
    let p2 = project(P2, "Ops", "private");
    let p3 = project(P3, "Empty", "private");
    t.add(
        get(&projects_path(&pre, 2, 0, "7.1")),
        list(vec![p1.clone(), p2.clone()]),
    );
    t.add(
        get(&projects_path(&pre, 2, 1, "7.1")),
        list(vec![p2.clone(), p3.clone()]),
    );
    t.add(
        get(&projects_path(&pre, 2, 2, "7.1")),
        list(vec![p3.clone()]),
    );
    t.add(
        get(&repos_path(&pre, P1, "7.1")),
        list(vec![
            repo(R_A, "web app", P1, "Fabrikam Fiber", serde_json::json!({})),
            repo(
                R_B,
                "old",
                P1,
                "Fabrikam Fiber",
                serde_json::json!({"isDisabled": true}),
            ),
            repo(
                R_C,
                "busy",
                P1,
                "Fabrikam Fiber",
                serde_json::json!({"isInMaintenance": true}),
            ),
            repo(
                R_D,
                "web-fork",
                P1,
                "Fabrikam Fiber",
                serde_json::json!({"isFork": true, "parentRepository": {"id": R_A}}),
            ),
        ]),
    );
    t.add(
        get(&repos_path(&pre, P2, "7.1")),
        list(vec![repo(
            R_E,
            "bad%name",
            P2,
            "Ops",
            serde_json::json!({}),
        )]),
    );
    t.add(get(&repos_path(&pre, P3, "7.1")), list(vec![]));
}

struct Fx {
    _dir: tempfile::TempDir,
    core: Arc<ReplayTransport>,
    host: AdoHost,
    id: Identity,
    pat_file: SecretRef,
}

fn pat_ident(dir: &std::path::Path) -> (SecretRef, AdoIdentity) {
    let p = dir.join("pat");
    std::fs::write(&p, format!("{PAT}\n")).unwrap();
    std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let s = SecretRef::File(p);
    (
        s.clone(),
        AdoIdentity {
            role: IdentityRole::Sync,
            cred: AdoCred::Pat { secret: s },
        },
    )
}

fn hid() -> HostId {
    HostId::new("ado").unwrap()
}

fn sync() -> Identity {
    Identity {
        id: IdentityId("sync".into()),
        host: hid(),
    }
}

fn services_fx(t: ReplayTransport, cfg_edit: impl FnOnce(&mut AdoConfig)) -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let (s, ident) = pat_ident(dir.path());
    let core = Arc::new(t);
    let mut cfg = AdoConfig::services(ORG);
    cfg.page_limit = 2;
    cfg_edit(&mut cfg);
    let host = AdoHost::new(
        hid(),
        cfg,
        AdoTransports {
            core: core.clone(),
            login: None,
            imds: None,
            vssps: None,
            vsaex: None,
        },
        BTreeMap::from([(IdentityId("sync".into()), ident)]),
    )
    .unwrap();
    Fx {
        _dir: dir,
        core,
        host,
        id: sync(),
        pat_file: s,
    }
}

fn server_fx(t: ReplayTransport) -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let (s, ident) = pat_ident(dir.path());
    let core = Arc::new(t);
    let mut cfg = AdoConfig::server(COLLECTION);
    cfg.page_limit = 2;
    let host = AdoHost::new(
        hid(),
        cfg,
        AdoTransports {
            core: core.clone(),
            login: None,
            imds: None,
            vssps: None,
            vsaex: None,
        },
        BTreeMap::from([(IdentityId("sync".into()), ident)]),
    )
    .unwrap();
    Fx {
        _dir: dir,
        core,
        host,
        id: sync(),
        pat_file: s,
    }
}

fn err_class<T: std::fmt::Debug>(r: Result<T, HostError>) -> ErrorClass {
    r.expect_err("expected an error").class()
}

fn rid(s: &str) -> HostRepoId {
    HostRepoId::new(s).unwrap()
}

#[test]
fn services_inventory_and_lifecycle() {
    let mut t = ReplayTransport::new(SERVICES_ORIGIN);
    services_stand(&mut t);
    let fx = services_fx(t, |_| {});
    let repos = all_repos(&fx.host, &fx.id);
    assert!(fx.core.misses().is_empty(), "{:?}", fx.core.misses());
    let by: BTreeMap<_, _> = repos
        .iter()
        .map(|m| (m.key.repo.as_str().to_string(), m))
        .collect();
    assert_eq!(by.len(), 5);

    let a = by[R_A];
    assert_eq!(a.repo_id, "ado/Fabrikam Fiber/web app");
    assert_eq!(a.visibility, Visibility::Public);
    // Built from the configured origin and validated names; the body's
    // remoteUrl / _links are never used (S7).
    assert_eq!(
        a.clone_url,
        "https://dev.azure.com/contoso-eng/Fabrikam%20Fiber/_git/web%20app"
    );
    assert!(!repos.iter().any(|m| m.clone_url.contains("evil")));
    assert_eq!(a.default_branch, None, "HEAD from ls-remote wins");
    assert!(fx.host.head_is_authoritative(a));
    let remote = fx.host.git_remote(a, &fx.id).unwrap();
    assert_eq!(remote.url, a.clone_url);
    assert!(!fx.host.skip_reconcile(a));

    // Disabled: hard exclusion flag; maintenance: kept, reconcile skipped.
    assert!(by[R_B].disabled && fx.host.skip_reconcile(by[R_B]));
    assert!(!by[R_C].disabled && fx.host.skip_reconcile(by[R_C]));
    assert!(fx.host.in_maintenance().contains(R_C));
    // D37: only maintenance is a cause the store does not already record
    // (disabled and the empty clone URL are in the repo row).
    assert_eq!(
        fx.host.skip_cause(by[R_C]),
        Some(lanternfish_scm::store::SyncHoldCause::HostMaintenance)
    );
    assert_eq!(fx.host.skip_cause(by[R_B]), None);
    assert_eq!(fx.host.skip_cause(a), None);
    assert_eq!(by[R_D].fork_of.as_ref().unwrap().repo.as_str(), R_A);

    // A name that cannot go into a git URL: listed (never "gone"), private,
    // unsyncable, and git_remote refuses it.
    let e = by[R_E];
    assert_eq!(e.visibility, Visibility::Private);
    assert!(e.clone_url.is_empty() && fx.host.skip_reconcile(e));
    assert!(fx.host.unsyncable().contains(R_E));
    assert_eq!(
        fx.host.skip_cause(e),
        None,
        "recorded as an empty clone URL"
    );
    assert_eq!(
        err_class(fx.host.git_remote(e, &fx.id)),
        ErrorClass::Protocol
    );

    // Every request: the org prefix, api-version 7.1, Basic with an empty
    // user, never the PAT in the URL.
    for r in fx.core.log() {
        assert!(r.path_and_query.starts_with("/contoso-eng/"));
        assert!(r.path_and_query.ends_with("api-version=7.1"));
        assert!(!r.path_and_query.contains(PAT));
        let auth = r.header("Authorization").unwrap();
        assert!(auth.expose().starts_with("Basic "));
        assert!(!format!("{r:?}").contains(PAT));
    }

    // The page token is the next project's GUID; resuming after a restart
    // (fresh host, no cache) relists projects and continues there.
    let mut t2 = ReplayTransport::new(SERVICES_ORIGIN);
    services_stand(&mut t2);
    let fx2 = services_fx(t2, |_| {});
    let p = block_on(
        fx2.host
            .list_repos(&fx2.id, Some(lanternfish_scm::host::PageToken(P2.into()))),
    )
    .unwrap();
    assert_eq!(p.items.len(), 1);
    assert_eq!(p.next.unwrap().0, P3);
    // A token naming a project that was deleted since continues with the
    // next project in GUID order; a malformed token is refused.
    let deleted = "00000000-0000-0000-0001-000000000000";
    let p = block_on(fx2.host.list_repos(
        &fx2.id,
        Some(lanternfish_scm::host::PageToken(deleted.into())),
    ))
    .unwrap();
    assert_eq!((p.items.len(), p.next.unwrap().0.as_str()), (4, P2));
    assert!(
        block_on(fx2.host.list_repos(
            &fx2.id,
            Some(lanternfish_scm::host::PageToken("../x".into()))
        ))
        .is_err()
    );
}

#[test]
fn public_to_private_flip_resets_through_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = lanternfish_scm::store::Store::open(&dir.path().join("s.db")).unwrap();
    store
        .upsert_host(
            &lanternfish_scm::store::HostRecord {
                id: hid(),
                base_url: SERVICES_ORIGIN.into(),
                caps: lanternfish_scm::caps::HostCaps::defaults(
                    lanternfish_scm::caps::HostKind::AdoServices,
                ),
                guard_mode: lanternfish_scm::guard::GuardMode::FailClosed,
            },
            UnixMillis(1),
        )
        .unwrap();
    let mut t = ReplayTransport::new(SERVICES_ORIGIN);
    services_stand(&mut t);
    let fx = services_fx(t, |_| {});
    let a = all_repos(&fx.host, &fx.id)
        .into_iter()
        .find(|m| m.key.repo.as_str() == R_A)
        .unwrap();
    store.upsert_repo(&a, UnixMillis(1)).unwrap();

    let mut t = ReplayTransport::new(SERVICES_ORIGIN);
    services_stand(&mut t);
    let pre = format!("/{ORG}");
    let p1 = project(P1, "Fabrikam Fiber", "private");
    let p2 = project(P2, "Ops", "private");
    t.add(get(&projects_path(&pre, 2, 0, "7.1")), list(vec![p1, p2]));
    let fx = services_fx(t, |_| {});
    let a2 = all_repos(&fx.host, &fx.id)
        .into_iter()
        .find(|m| m.key.repo.as_str() == R_A)
        .unwrap();
    assert_eq!(a2.visibility, Visibility::Private);
    let up = store.upsert_repo(&a2, UnixMillis(2)).unwrap();
    assert!(up.events.iter().any(|e| matches!(
        e,
        RepoEvent::VisibilityChanged {
            from: Visibility::Public,
            to: Visibility::Private,
            ..
        }
    )));
}

#[test]
fn rename_and_transfer_keep_the_guid() {
    let mut t = ReplayTransport::new(SERVICES_ORIGIN);
    services_stand(&mut t);
    let pre = format!("/{ORG}");
    // R_A moved from P1 to P2 and was renamed.
    t.add(
        get(&repos_path(&pre, P1, "7.1")),
        list(vec![repo(
            R_B,
            "old",
            P1,
            "Fabrikam Fiber",
            serde_json::json!({}),
        )]),
    );
    t.add(
        get(&repos_path(&pre, P2, "7.1")),
        list(vec![repo(
            R_A,
            "web-app-2",
            P2,
            "Ops",
            serde_json::json!({}),
        )]),
    );
    let fx = services_fx(t, |_| {});
    let a = all_repos(&fx.host, &fx.id)
        .into_iter()
        .find(|m| m.key.repo.as_str() == R_A)
        .unwrap();
    assert_eq!(a.repo_id, "ado/Ops/web-app-2");
    assert_eq!(a.visibility, Visibility::Private);
}

#[test]
fn paging_anomalies_fail_the_whole_listing() {
    let pre = format!("/{ORG}");
    let p1 = project(P1, "A", "private");
    let p2 = project(P2, "B", "private");
    let p3 = project(P3, "C", "private");
    let run = |edit: &dyn Fn(&mut ReplayTransport), cfg: &dyn Fn(&mut AdoConfig)| {
        let mut t = ReplayTransport::new(SERVICES_ORIGIN);
        services_stand(&mut t);
        edit(&mut t);
        let fx = services_fx(t, cfg);
        block_on(fx.host.list_repos(&fx.id, None)).map(|p| p.items.len())
    };
    // The overlap entry is missing: the listing shifted.
    let shifted = run(
        &|t| {
            t.add(
                get(&projects_path(&pre, 2, 1, "7.1")),
                list(vec![p3.clone()]),
            )
        },
        &|_| {},
    );
    assert_eq!(err_class(shifted), ErrorClass::Transient);
    // A project repeated (beyond the overlap).
    let repeated = run(
        &|t| {
            t.add(
                get(&projects_path(&pre, 2, 1, "7.1")),
                list(vec![p2.clone(), p1.clone()]),
            )
        },
        &|_| {},
    );
    assert_eq!(err_class(repeated), ErrorClass::Protocol);
    // count disagrees with value.
    let count = run(
        &|t| {
            t.add(
                get(&projects_path(&pre, 2, 0, "7.1")),
                json(
                    200,
                    serde_json::json!({"count": 3, "value": [p1.clone(), p2.clone()]}),
                ),
            )
        },
        &|_| {},
    );
    assert_eq!(err_class(count), ErrorClass::Protocol);
    // A failure mid-sequence.
    let mid = run(
        &|t| {
            t.add(
                get(&projects_path(&pre, 2, 1, "7.1")),
                json(500, serde_json::json!({})),
            )
        },
        &|_| {},
    );
    assert_eq!(err_class(mid), ErrorClass::Transient);
    // The page cap.
    let cap = run(&|_| {}, &|c| c.max_pages = 2);
    assert_eq!(err_class(cap), ErrorClass::Protocol);
    // A repo listing at the body cap is refused as possibly cut.
    let at_cap = run(&|_| {}, &|c| c.repo_list_cap = 64);
    assert_eq!(err_class(at_cap), ErrorClass::Protocol);
    // A repo that names another project.
    let foreign = run(
        &|t| {
            t.add(
                get(&repos_path(&pre, P1, "7.1")),
                list(vec![repo(R_A, "x", P2, "B", serde_json::json!({}))]),
            )
        },
        &|_| {},
    );
    assert_eq!(err_class(foreign), ErrorClass::Protocol);
    // A non-GUID id.
    let bad_id = run(
        &|t| {
            t.add(
                get(&projects_path(&pre, 2, 0, "7.1")),
                list(vec![project("../../x", "A", "private")]),
            )
        },
        &|_| {},
    );
    assert_eq!(err_class(bad_id), ErrorClass::Protocol);
}

#[test]
fn sign_in_pages_and_throttling() {
    let pre = format!("/{ORG}");
    let first = projects_path(&pre, 2, 0, "7.1");
    for bad in [
        Response {
            status: 203,
            headers: vec![],
            body: b"{}".to_vec(),
        },
        Response {
            status: 200,
            headers: vec![("content-type".into(), "text/html".into())],
            body: b"<html>Sign in</html>".to_vec(),
        },
    ] {
        let mut t = ReplayTransport::new(SERVICES_ORIGIN);
        services_stand(&mut t);
        t.add(get(&first), bad);
        let fx = services_fx(t, |_| {});
        assert_eq!(
            err_class(block_on(fx.host.list_repos(&fx.id, None))),
            ErrorClass::CredentialFailure
        );
    }

    // A delayed 200 with Retry-After: the body is used and the bucket is
    // paused; the TSTU headers teach the cost and the limit.
    let mut t = ReplayTransport::new(SERVICES_ORIGIN);
    services_stand(&mut t);
    let p1 = project(P1, "Fabrikam Fiber", "public");
    let p2 = project(P2, "Ops", "private");
    t.add(
        get(&first),
        with_headers(
            list(vec![p1, p2]),
            &[
                ("retry-after", "12"),
                ("x-ratelimit-cost", "1.5"),
                ("x-ratelimit-limit", "150"),
                ("x-ratelimit-remaining", "0"),
                ("x-ratelimit-delay", "29.5"),
            ],
        ),
    );
    let fx = services_fx(t, |_| {});
    let before = fx.host.cost(&Op::ListRepos);
    assert_eq!(before.0[0], (BucketId("tstu".into()), 0.05));
    assert_eq!(all_repos(&fx.host, &fx.id).len(), 5);
    let th = fx.host.drain_throttle();
    assert_eq!(
        th,
        vec![(
            BucketId("tstu".into()),
            Some(std::time::Duration::from_secs(12))
        )]
    );
    assert_eq!(
        fx.host.cost(&Op::ListRepos).0[0],
        (BucketId("tstu".into()), 1.5)
    );
    assert_eq!(
        fx.host.drain_learned_limits(),
        vec![(BucketId("tstu".into()), 120.0)]
    );
    assert_eq!(fx.host.rate_remaining(), Some(0.0));
    // Git carries the pessimistic prior plus a concurrency slot.
    assert_eq!(
        fx.host.cost(&Op::Fetch).0,
        vec![
            (BucketId("tstu".into()), 0.5),
            (BucketId("git".into()), 1.0)
        ]
    );

    // 429 TF400733: Throttled, recorded for the budget.
    let mut t = ReplayTransport::new(SERVICES_ORIGIN);
    services_stand(&mut t);
    t.add(
        get(&first),
        with_headers(
            json(429, serde_json::json!({"message": "TF400733: The request has been canceled: Request was blocked"})),
            &[("retry-after", "30")],
        ),
    );
    let fx = services_fx(t, |_| {});
    assert_eq!(
        err_class(block_on(fx.host.list_repos(&fx.id, None))),
        ErrorClass::Throttled
    );
    assert_eq!(fx.host.drain_throttle().len(), 1);

    // The ADO REST timeout outlasts the documented 30 s delay.
    assert!(REST_TIMEOUT >= std::time::Duration::from_secs(60));
}

fn version_400() -> Response {
    json(
        400,
        serde_json::json!({
            "message": "The requested REST API version of 7.1 is out of range for this server. The latest REST API version this server supports is 7.0.",
            "typeKey": "VssVersionOutOfRangeException"
        }),
    )
}

fn server_stand(t: &mut ReplayTransport, ver: &str) {
    let p1 = project(P1, "Legacy", "private");
    t.add(get(&projects_path(COLLECTION, 2, 0, ver)), list(vec![p1]));
    t.add(
        get(&repos_path(COLLECTION, P1, ver)),
        list(vec![repo(R_A, "core", P1, "Legacy", serde_json::json!({}))]),
    );
}

#[test]
fn server_probes_7_1_then_falls_back_to_7_0() {
    let mut t = ReplayTransport::new(SERVER_ORIGIN);
    t.add(
        get(&format!(
            "{COLLECTION}/_apis/projects?$top=1&api-version=7.1"
        )),
        version_400(),
    );
    t.add(
        get(&format!(
            "{COLLECTION}/_apis/projects?$top=1&api-version=7.0"
        )),
        list(vec![project(P1, "Legacy", "private")]),
    );
    server_stand(&mut t, "7.0");
    let fx = server_fx(t);
    let repos = all_repos(&fx.host, &fx.id);
    assert!(fx.core.misses().is_empty(), "{:?}", fx.core.misses());
    assert_eq!(fx.host.api_version_known(), Some(ApiVersion::V7_0));
    assert_eq!(repos.len(), 1);
    assert_eq!(
        repos[0].clone_url,
        "http://ado.example.test:8080/tfs/DefaultCollection/Legacy/_git/core"
    );
    assert!(
        fx.core
            .log()
            .iter()
            .all(|r| r.path_and_query.starts_with(COLLECTION))
    );
    // Server buckets: a configured window and git concurrency.
    let b = fx.host.default_buckets();
    assert_eq!(b[0].id.0, "rest");
    assert_eq!(
        fx.host.cost(&Op::ListRepos).0,
        vec![(BucketId("rest".into()), 1.0)]
    );
}

#[test]
fn server_does_not_fall_back_on_other_400s() {
    let mut t = ReplayTransport::new(SERVER_ORIGIN);
    t.add(
        get(&format!(
            "{COLLECTION}/_apis/projects?$top=1&api-version=7.1"
        )),
        json(400, serde_json::json!({"message": "Invalid argument"})),
    );
    let fx = server_fx(t);
    assert_eq!(
        err_class(block_on(fx.host.list_repos(&fx.id, None))),
        ErrorClass::Protocol
    );
    assert!(
        !fx.core
            .log()
            .iter()
            .any(|r| r.path_and_query.contains("7.0"))
    );
    assert_eq!(fx.host.api_version_known(), None);
}

#[test]
fn server_7_1_and_iis_basic_auth_hint() {
    let mut t = ReplayTransport::new(SERVER_ORIGIN);
    t.add(
        get(&format!(
            "{COLLECTION}/_apis/projects?$top=1&api-version=7.1"
        )),
        list(vec![project(P1, "Legacy", "private")]),
    );
    server_stand(&mut t, "7.1");
    let fx = server_fx(t);
    assert_eq!(all_repos(&fx.host, &fx.id).len(), 1);
    assert_eq!(fx.host.api_version_known(), Some(ApiVersion::V7_1));

    let mut t = ReplayTransport::new(SERVER_ORIGIN);
    t.add(
        get(&format!(
            "{COLLECTION}/_apis/projects?$top=1&api-version=7.1"
        )),
        Response {
            status: 401,
            headers: vec![],
            body: vec![],
        },
    );
    let fx = server_fx(t);
    let rec = record(&fx, CredKind::Pat, Some(far()));
    let rep = block_on(fx.host.validate_credential(&rec)).unwrap();
    assert!(!rep.accepted);
    assert!(
        rep.rejections.iter().any(|r| r.contains("IIS")),
        "{:?}",
        rep.rejections
    );
    assert!(rep.warnings.iter().any(|w| w.contains("plain http")));
}

fn far() -> UnixMillis {
    UnixMillis(UnixMillis::now().0 + 365 * 86_400_000)
}

fn record(fx: &Fx, kind: CredKind, expires_at: Option<UnixMillis>) -> CredentialRecord {
    CredentialRecord {
        id: fx.id.id.clone(),
        host: hid(),
        role: IdentityRole::Sync,
        principal: None,
        kind,
        secret: fx.pat_file.clone(),
        scopes: vec![],
        expires_at,
    }
}

#[test]
fn validate_credential_services() {
    let mut t = ReplayTransport::new(SERVICES_ORIGIN);
    services_stand(&mut t);
    let pre = format!("/{ORG}");
    t.add(
        get(&format!("{pre}/_apis/projects?$top=1&api-version=7.1")),
        list(vec![project(P1, "Fabrikam Fiber", "public")]),
    );
    let fx = services_fx(t, |_| {});
    let ok = block_on(
        fx.host
            .validate_credential(&record(&fx, CredKind::ScopedPat, Some(far()))),
    )
    .unwrap();
    assert!(ok.accepted, "{ok:?}");
    assert!(
        ok.warnings
            .iter()
            .any(|w| w.contains("organization-scoped PAT"))
    );

    for (kind, exp, needle) in [
        (CredKind::Pat, Some(far()), "scoped_pat"),
        (CredKind::GlobalPat, Some(far()), "2027-01-27"),
        (CredKind::OAuth, Some(far()), "2026"),
        (CredKind::Ntlm, Some(far()), "NTLM"),
        (CredKind::ScopedPat, None, "expires_at"),
        (CredKind::ScopedPat, Some(UnixMillis(1)), "expired"),
    ] {
        let r = block_on(fx.host.validate_credential(&record(&fx, kind, exp))).unwrap();
        assert!(!r.accepted, "{kind:?}");
        assert!(
            r.rejections.iter().any(|x| x.contains(needle)),
            "{kind:?}: {:?}",
            r.rejections
        );
    }
    let mut user = record(&fx, CredKind::ScopedPat, Some(far()));
    user.role = IdentityRole::User;
    assert!(
        !block_on(fx.host.validate_credential(&user))
            .unwrap()
            .accepted
    );
}

#[test]
fn origins_are_fixed_on_services() {
    let mk = |core: &str, login: Option<&str>| {
        let mut cfg = AdoConfig::services(ORG);
        cfg.page_limit = 2;
        AdoHost::new(
            hid(),
            cfg,
            AdoTransports {
                core: Arc::new(ReplayTransport::new(core)),
                login: login.map(|l| Arc::new(ReplayTransport::new(l)) as _),
                imds: None,
                vssps: None,
                vsaex: None,
            },
            BTreeMap::new(),
        )
    };
    assert!(mk(SERVICES_ORIGIN, Some(LOGIN_ORIGIN)).is_ok());
    assert!(mk("https://evil.example.test", None).is_err());
    assert!(mk(SERVICES_ORIGIN, Some("https://login.evil.example.test")).is_err());
    let bad_org = AdoHost::new(
        hid(),
        AdoConfig::services("a/b"),
        AdoTransports {
            core: Arc::new(ReplayTransport::new(SERVICES_ORIGIN)),
            login: None,
            imds: None,
            vssps: None,
            vsaex: None,
        },
        BTreeMap::new(),
    );
    assert!(bad_org.is_err());
    let bad_collection = AdoHost::new(
        hid(),
        AdoConfig::server("/tfs/../x"),
        AdoTransports {
            core: Arc::new(ReplayTransport::new(SERVER_ORIGIN)),
            login: None,
            imds: None,
            vssps: None,
            vsaex: None,
        },
        BTreeMap::new(),
    );
    assert!(bad_collection.is_err());
}

fn token_resp(tok: &str, expires_in: serde_json::Value) -> Response {
    json(
        200,
        serde_json::json!({"token_type": "Bearer", "expires_in": expires_in, "access_token": tok}),
    )
}

#[test]
fn entra_service_principal_tokens_are_cached_and_refreshed() {
    let dir = tempfile::tempdir().unwrap();
    let sp = dir.path().join("sp");
    std::fs::write(&sp, "client-secret-value\n").unwrap();
    std::fs::set_permissions(&sp, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let mut core = ReplayTransport::new(SERVICES_ORIGIN);
    services_stand(&mut core);
    let core = Arc::new(core);
    let mut login = ReplayTransport::new(LOGIN_ORIGIN);
    login.add(
        ReplayKey {
            method: Method::Post,
            path_and_query: format!("/{TENANT}/oauth2/v2.0/token"),
            sudo: None,
        },
        token_resp("eyJ.sp.token", serde_json::json!(3600)),
    );
    let login = Arc::new(login);
    let now = Arc::new(AtomicU64::new(0));
    let clock_now = now.clone();
    let mut cfg = AdoConfig::services(ORG);
    cfg.page_limit = 2;
    cfg.tenant_id = Some(TENANT.into());
    let host = AdoHost::new(
        hid(),
        cfg,
        AdoTransports {
            core: core.clone(),
            login: Some(login.clone()),
            imds: None,
            vssps: None,
            vsaex: None,
        },
        BTreeMap::from([(
            IdentityId("sync".into()),
            AdoIdentity {
                role: IdentityRole::Sync,
                cred: AdoCred::EntraSecret {
                    client_id: CLIENT.into(),
                    secret: SecretRef::File(sp),
                },
            },
        )]),
    )
    .unwrap()
    .with_clock(Arc::new(move || clock_now.load(Ordering::SeqCst)));
    let id = sync();
    assert_eq!(all_repos(&host, &id).len(), 5);
    assert_eq!(login.log().len(), 1, "one token for the whole listing");
    let body = String::from_utf8(login.log()[0].body.clone().unwrap()).unwrap();
    assert!(body.contains("grant_type=client_credentials"));
    assert!(body.contains("scope=499b84ac-1321-427f-aa17-267ca6975798%2F.default"));
    for r in core.log() {
        assert_eq!(
            r.header("Authorization").unwrap().expose(),
            "Bearer eyJ.sp.token"
        );
        assert!(!format!("{r:?}").contains("eyJ.sp.token"));
    }
    // 55 min later (5 min before expiry) the token is refreshed.
    now.store(3_300_000, Ordering::SeqCst);
    block_on(host.list_repos(&id, None)).unwrap();
    assert_eq!(login.log().len(), 2);
    // A refused credential is a credential failure naming only the code.
    let cred = block_on(host.git_cred(&id.id)).unwrap();
    assert_eq!(cred.authorization.unwrap().expose(), "Bearer eyJ.sp.token");
}

#[test]
fn managed_identity_and_refused_forms() {
    let mut core = ReplayTransport::new(SERVICES_ORIGIN);
    services_stand(&mut core);
    let mut imds = ReplayTransport::new(IMDS_ORIGIN);
    imds.add(
        get(
            "/metadata/identity/oauth2/token?api-version=2018-02-01&resource=499b84ac-1321-427f-aa17-267ca6975798",
        ),
        token_resp("eyJ.mi.token", serde_json::json!("86399")),
    );
    let imds = Arc::new(imds);
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("key");
    std::fs::write(&key, "k").unwrap();
    std::fs::set_permissions(&key, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let mut cfg = AdoConfig::services(ORG);
    cfg.page_limit = 2;
    let host = AdoHost::new(
        hid(),
        cfg,
        AdoTransports {
            core: Arc::new(core),
            login: None,
            imds: Some(imds.clone()),
            vssps: None,
            vsaex: None,
        },
        BTreeMap::from([
            (
                IdentityId("sync".into()),
                AdoIdentity {
                    role: IdentityRole::Sync,
                    cred: AdoCred::EntraManagedIdentity { client_id: None },
                },
            ),
            (
                IdentityId("cert".into()),
                AdoIdentity {
                    role: IdentityRole::Sync,
                    cred: AdoCred::EntraCertificate {
                        client_id: CLIENT.into(),
                        key: SecretRef::File(key),
                    },
                },
            ),
        ]),
    )
    .unwrap();
    assert_eq!(all_repos(&host, &sync()).len(), 5);
    assert_eq!(imds.log()[0].header("Metadata").unwrap().expose(), "true");
    let cert = Identity {
        id: IdentityId("cert".into()),
        host: hid(),
    };
    let e = block_on(host.list_repos(&cert, None)).unwrap_err();
    assert!(matches!(&e, HostError::CredentialFailure { detail, .. } if detail.contains("A-M8")));
}

#[test]
fn get_repo_prs_refs_and_recycle_bin() {
    let mut t = ReplayTransport::new(SERVICES_ORIGIN);
    services_stand(&mut t);
    let pre = format!("/{ORG}");
    t.add(
        get(&format!(
            "{pre}/_apis/git/repositories/{R_A}?api-version=7.1"
        )),
        json(
            200,
            repo(R_A, "web app", P1, "Fabrikam Fiber", serde_json::json!({})),
        ),
    );
    // Another repo answers for R_B: ours is not there.
    t.add(
        get(&format!(
            "{pre}/_apis/git/repositories/{R_B}?api-version=7.1"
        )),
        json(
            200,
            repo(R_C, "busy", P1, "Fabrikam Fiber", serde_json::json!({})),
        ),
    );
    t.add(
        get(&format!(
            "{pre}/_apis/git/repositories/{R_C}?api-version=7.1"
        )),
        json(
            404,
            serde_json::json!({"message": "TF401019: The Git repository does not exist"}),
        ),
    );
    t.add(
        get(&format!(
            "{pre}/{P1}/_apis/git/recycleBin/repositories?api-version=7.1"
        )),
        list(vec![serde_json::json!({"id": R_C, "name": "busy"})]),
    );
    let pr = |id: i64, src: &str, fork: bool| {
        let mut v = serde_json::json!({
            "pullRequestId": id, "status": "active", "sourceRefName": src,
            "targetRefName": "refs/heads/main",
            "repository": {"id": R_A, "project": {"id": P1, "name": "Fabrikam Fiber"}},
        });
        if fork {
            v["forkSource"] = serde_json::json!({"name": src, "repository": {"id": R_D}});
        }
        v
    };
    let prs = |skip: usize| {
        format!(
            "{pre}/_apis/git/repositories/{R_A}/pullrequests?searchCriteria.status=active&$top=2&$skip={skip}&api-version=7.1"
        )
    };
    t.add(
        get(&prs(0)),
        list(vec![
            pr(3, "refs/heads/feat", false),
            pr(2, "refs/heads/fork-work", true),
        ]),
    );
    t.add(
        get(&prs(1)),
        list(vec![
            pr(2, "refs/heads/fork-work", true),
            pr(1, "refs/heads/bad..ref", false),
        ]),
    );
    t.add(
        get(&prs(2)),
        list(vec![pr(1, "refs/heads/bad..ref", false)]),
    );
    let refs = |tok: Option<&str>| match tok {
        None => format!("{pre}/_apis/git/repositories/{R_A}/refs?$top=1000&api-version=7.1"),
        Some(t) => format!(
            "{pre}/_apis/git/repositories/{R_A}/refs?$top=1000&continuationToken={t}&api-version=7.1"
        ),
    };
    let oid = |c: char| c.to_string().repeat(40);
    t.add(
        get(&refs(None)),
        with_headers(
            list(vec![
                serde_json::json!({"name": "refs/heads/main", "objectId": oid('a')}),
            ]),
            &[("x-ms-continuationtoken", "page2")],
        ),
    );
    t.add(
        get(&refs(Some("page2"))),
        list(vec![
            serde_json::json!({"name": "refs/tags/v1", "objectId": oid('b')}),
        ]),
    );
    let fx = services_fx(t, |_| {});
    let id = &fx.id;
    let a = block_on(fx.host.get_repo(id, &rid(R_A))).unwrap();
    assert_eq!(a.repo_id, "ado/Fabrikam Fiber/web app");
    // No visibility in Get Repository and no cached listing: private.
    assert_eq!(a.visibility, Visibility::Private);
    assert_eq!(
        err_class(block_on(fx.host.get_repo(id, &rid(R_B)))),
        ErrorClass::ResourceGoneUnconfirmed
    );
    assert_eq!(
        err_class(block_on(fx.host.get_repo(id, &rid(R_C)))),
        ErrorClass::ResourceGoneUnconfirmed
    );
    assert!(block_on(fx.host.recycle_bin(id, P1)).unwrap().contains(R_C));

    let p = block_on(fx.host.list_prs(id, &rid(R_A), None)).unwrap();
    let got: Vec<_> = p
        .items
        .iter()
        .map(|p| (p.id.as_str(), p.source_ref.as_str(), p.same_repo))
        .collect();
    assert_eq!(
        got,
        vec![
            ("3", "refs/heads/feat", true),
            ("2", "refs/heads/fork-work", false)
        ]
    );

    let r = block_on(fx.host.list_refs_rest(id, &rid(R_A))).unwrap();
    assert_eq!(
        r,
        vec![
            ("refs/heads/main".to_string(), oid('a')),
            ("refs/tags/v1".to_string(), oid('b')),
        ]
    );
    assert!(fx.core.misses().is_empty(), "{:?}", fx.core.misses());

    // After a listing, Get Repository takes the project's visibility.
    all_repos(&fx.host, id);
    let a = block_on(fx.host.get_repo(id, &rid(R_A))).unwrap();
    assert_eq!(a.visibility, Visibility::Public);
}

#[test]
fn refs_full_page_without_token_fails() {
    let mut t = ReplayTransport::new(SERVICES_ORIGIN);
    let pre = format!("/{ORG}");
    let many: Vec<_> = (0..1000)
        .map(
            |i| serde_json::json!({"name": format!("refs/heads/b{i}"), "objectId": "c".repeat(40)}),
        )
        .collect();
    t.add(
        get(&format!(
            "{pre}/_apis/git/repositories/{R_A}/refs?$top=1000&api-version=7.1"
        )),
        list(many),
    );
    let fx = services_fx(t, |_| {});
    assert_eq!(
        err_class(block_on(fx.host.list_refs_rest(&fx.id, &rid(R_A)))),
        ErrorClass::Protocol
    );
}

/// Before slice A4 nothing grants: every permission path is an error, so
/// repos stay `pending` (S1), never an empty "confirmed" snapshot.
#[test]
fn permissions_fail_closed_without_their_origins() {
    // No Identities / entitlements transports: an error, never an empty
    // snapshot (the repo stays pending, S1).
    let fx = services_fx(ReplayTransport::new(SERVICES_ORIGIN), |_| {});
    assert!(block_on(fx.host.sync_perms_repo(&fx.id, &rid(R_A))).is_err());
    let g = lanternfish_scm::model::HostGroup {
        host: hid(),
        group: "g".into(),
    };
    assert!(block_on(fx.host.expand_group(&fx.id, &g)).is_err());
    let acct = lanternfish_scm::model::HostAccount {
        host: hid(),
        account: "a".into(),
    };
    assert!(
        block_on(
            fx.host
                .check_ref_access(&fx.id, &acct, &rid(R_A), "refs/heads/main")
        )
        .is_err()
    );
    // A delivery for no known record hints everything it may cover.
    let d = Delivery {
        subscription: "s".into(),
        headers: vec![],
        body_prefix: b"{\"eventType\":\"git.push\"}".to_vec(),
        truncated: false,
    };
    assert_eq!(
        fx.host.parse_hint(&d),
        vec![Hint::Unparsed {
            subscription: "s".into()
        }]
    );
    assert_eq!(fx.host.flavor(), AdoFlavor::Services);
}

/// TM-G18 (security-gaps §4.2): Azure DevOps pages by continuation token
/// and never follows a host-supplied link. A token shaped like another
/// origin, a path, an encoded `//`, or carrying `?`, `#` or a newline is
/// either refused (`Protocol`) or sent percent-encoded inside the query on
/// the configured origin; never as a URL. Hostile listing page tokens end
/// in `Protocol` with nothing sent elsewhere.
#[test]
fn paging_stays_on_the_origin() {
    let pre = format!("/{ORG}");
    let first = format!("{pre}/_apis/git/repositories/{R_A}/refs?$top=1000&api-version=7.1");
    let oid = "a".repeat(40);
    for tok in [
        "@evil.example.test",
        "//evil.example.test/x",
        "%2F%2Fevil.example.test",
        "https://evil.example.test/x",
        "a?b=c",
        "a#b",
        "a\nb",
        "a b",
    ] {
        let mut t = ReplayTransport::new(SERVICES_ORIGIN);
        t.add(
            get(&first),
            with_headers(
                list(vec![
                    serde_json::json!({"name": "refs/heads/main", "objectId": oid}),
                ]),
                &[
                    ("x-ms-continuationtoken", tok),
                    ("Link", "<https://evil.example.test/x>; rel=\"next\""),
                ],
            ),
        );
        let fx = services_fx(t, |_| {});
        let r = block_on(fx.host.list_refs_rest(&fx.id, &rid(R_A)));
        // The second page is not recorded: it fails either way, never a
        // short success.
        assert!(r.is_err(), "{tok:?}: {r:?}");
        let sent: Vec<String> = fx
            .core
            .log()
            .into_iter()
            .map(|q| q.path_and_query)
            .collect();
        common::assert_on_origin(SERVICES_ORIGIN, &sent);
        for p in &sent[1..] {
            assert!(
                p.starts_with(&format!("{pre}/_apis/git/repositories/{R_A}/refs?")),
                "{tok:?}: {p}"
            );
            assert!(!p.contains("//") && !p.contains('@'), "{tok:?}: {p}");
        }
    }
    let fx = services_fx(ReplayTransport::new(SERVICES_ORIGIN), |_| {});
    let sent = || -> Vec<String> {
        fx.core
            .log()
            .into_iter()
            .map(|q| q.path_and_query)
            .collect()
    };
    for tok in common::HOSTILE_TOKENS {
        let before = sent().len();
        let r = block_on(fx.host.list_repos(
            &fx.id,
            Some(lanternfish_scm::host::PageToken(tok.to_string())),
        ));
        assert!(r.is_err(), "{tok:?}");
        let after = sent();
        if after.len() > before {
            common::assert_on_origin(SERVICES_ORIGIN, &after[before..]);
        }
    }
}

/// R61 B2: before and after every git exchange, the repo read by its GUID
/// still has the project and repo names the clone URL is built from. A
/// rename (another repo may now hold the old name), a stale stored URL, a
/// repo gone or answered as another, or another host's repo refuses. The
/// refusal names no repository or ref.
#[test]
fn git_location_reads_the_guid_and_compares_the_names() {
    let pre = format!("/{ORG}");
    let by_id = |g: &str| get(&format!("{pre}/_apis/git/repositories/{g}?api-version=7.1"));
    let stand = |name: &str| {
        let mut t = ReplayTransport::new(SERVICES_ORIGIN);
        services_stand(&mut t);
        t.add(
            by_id(R_A),
            json(
                200,
                repo(R_A, name, P1, "Fabrikam Fiber", serde_json::json!({})),
            ),
        );
        // Another repo answers for R_B: ours is not there.
        t.add(
            by_id(R_B),
            json(
                200,
                repo(R_C, "busy", P1, "Fabrikam Fiber", serde_json::json!({})),
            ),
        );
        t.add(
            by_id(R_C),
            json(
                404,
                serde_json::json!({"message": "TF401019: The Git repository does not exist"}),
            ),
        );
        t
    };
    let fx = services_fx(stand("web app"), |_| {});
    let id = &fx.id;
    let a = block_on(fx.host.get_repo(id, &rid(R_A))).unwrap();
    assert_eq!(
        a.clone_url,
        "https://dev.azure.com/contoso-eng/Fabrikam%20Fiber/_git/web%20app"
    );
    let confirm =
        |f: &Fx, m: &RepoMeta, url: &str| block_on(f.host.confirm_git_location(&f.id, m, url));
    confirm(&fx, &a, &a.clone_url).unwrap();
    // The URL git would use is not where R_A lives (a stale store).
    let stale = "https://dev.azure.com/contoso-eng/Fabrikam%20Fiber/_git/web%20app-old";
    assert_eq!(err_class(confirm(&fx, &a, stale)), ErrorClass::Transient);
    // Gone, or answered as another repo: refused.
    for g in [R_B, R_C] {
        let m = RepoMeta {
            key: RepoKey::new(hid(), rid(g)),
            ..a.clone()
        };
        assert!(confirm(&fx, &m, &a.clone_url).is_err());
    }
    // Another host's repo: refused without a request.
    let n = fx.core.log().len();
    let foreign = RepoMeta {
        key: RepoKey::new(HostId::new("other").unwrap(), rid(R_A)),
        ..a.clone()
    };
    assert_eq!(
        err_class(confirm(&fx, &foreign, &a.clone_url)),
        ErrorClass::Protocol
    );
    assert_eq!(fx.core.log().len(), n);
    // Renamed: R_A is now "web app 2", so the old URL may serve another
    // repo. Transient, and the detail names neither repo.
    let fx = services_fx(stand("web app 2"), |_| {});
    let e = confirm(&fx, &a, &a.clone_url).unwrap_err();
    assert_eq!(e.class(), ErrorClass::Transient);
    let msg = format!("{e} {e:?}");
    for s in [R_A, "web", "Fabrikam", "refs/"] {
        assert!(!msg.contains(s), "{s} in {msg}");
    }
}
