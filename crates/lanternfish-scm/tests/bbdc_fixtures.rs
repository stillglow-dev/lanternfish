//! Bitbucket DC adapter against recorded-response fixtures (no network).
//!
//! `fixtures/bbdc/stand.json` is synthesized by `fixtures/bbdc/gen.py` from
//! the documented 10.5 REST shapes [BD8] and payloads [BD11]; it is **not a
//! capture**. The generator's header lists which shapes the swagger confirms
//! and which are inferred. The ground truth is the shared stand matrix
//! (`fixtures/gitea/expected.tsv`, rows for `all`/`bitbucket`). The live test
//! (`bbdc_live.rs`) runs the same assertion against a licensed stand.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;

use common::{all_repos, bbdc_matrix_mismatches, block_on};
use lanternfish_scm::caps::HostKind;
use lanternfish_scm::cred::{CredKind, CredentialRecord, IdentityRole, SecretRef};
use lanternfish_scm::error::{BucketId, ErrorClass, HostError};
use lanternfish_scm::host::{
    CodeHost, Delivery, Hint, Identity, Op, ReceiverTarget, SubHealth, SubScope, Subscription,
    UserCredHandle,
};
use lanternfish_scm::hosts::bbdc::{
    BbdcConfig, BbdcHost, BbdcIdentity, GitAuth, RestAuth, deny_evidence, inactive_evidence, loss,
};
use lanternfish_scm::http::{Method, ReplayKey, ReplayTransport, Response};
use lanternfish_scm::model::{
    AclUnit, HostAccount, HostId, HostRepoId, IdentityId, LossReason, RepoKey, Subject, UnixMillis,
    Visibility,
};
use lanternfish_scm::readers::parse_expected;
use lanternfish_scm::receiver::{self, Limits, SubEntry, Verifier};

const ORIGIN: &str = "http://bbdc.example.test:7990";
const SYNC_TOKEN: &str = "sync-token-value";
const USERS: [&str; 6] = ["alice", "bob", "carol", "dave", "erin", "frank"];

struct Fx {
    dir: tempfile::TempDir,
    replay: Arc<ReplayTransport>,
    host: BbdcHost,
    id: Identity,
    users: BTreeMap<String, IdentityId>,
}

fn replay() -> ReplayTransport {
    let v: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/bbdc/stand.json")).unwrap();
    assert_eq!(v["origin"], ORIGIN);
    let mut t = ReplayTransport::new(ORIGIN);
    for e in v["exchanges"].as_array().unwrap() {
        let method = match e["method"].as_str().unwrap() {
            "GET" => Method::Get,
            "POST" => Method::Post,
            m => panic!("method {m}"),
        };
        let headers = e["headers"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string()))
            .collect();
        t.add(
            ReplayKey {
                method,
                path_and_query: e["path"].as_str().unwrap().into(),
                sudo: e["sudo"].as_str().map(String::from),
            },
            Response {
                status: e["status"].as_u64().unwrap() as u16,
                headers,
                body: if e["body"].is_null() {
                    vec![]
                } else {
                    serde_json::to_vec(&e["body"]).unwrap()
                },
            },
        );
    }
    for u in USERS {
        t.label_auth(&format!("Bearer user-token-{u}"), &format!("user:{u}"));
    }
    t
}

fn key(path: &str) -> ReplayKey {
    ReplayKey {
        method: Method::Get,
        path_and_query: path.into(),
        sudo: None,
    }
}

fn json(code: u16, v: serde_json::Value) -> Response {
    Response {
        status: code,
        headers: vec![],
        body: serde_json::to_vec(&v).unwrap(),
    }
}

fn status(code: u16) -> Response {
    Response {
        status: code,
        headers: vec![],
        body: b"{\"errors\":[]}".to_vec(),
    }
}

fn sync_ident(dir: &std::path::Path) -> BbdcIdentity {
    let tok = dir.join("sync-token");
    std::fs::write(&tok, format!("{SYNC_TOKEN}\n")).unwrap();
    std::fs::set_permissions(&tok, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    BbdcIdentity {
        secret: SecretRef::File(tok),
        role: IdentityRole::Sync,
        auth: RestAuth::Bearer,
        username: Some("stadmin".into()),
        token_id: Some("252973515069".into()),
        scopes: vec![],
        git_auth: GitAuth::default(),
    }
}

fn fx_with(t: ReplayTransport, cfg: BbdcConfig, sync: Option<BbdcIdentity>) -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let replay = Arc::new(t);
    let host_id = HostId::new("bbdc").unwrap();
    let sid = IdentityId("sync".into());
    let mut idents =
        BTreeMap::from([(sid.clone(), sync.unwrap_or_else(|| sync_ident(dir.path())))]);
    let mut users = BTreeMap::new();
    for u in USERS {
        let p = dir.path().join(format!("tok-{u}"));
        std::fs::write(&p, format!("user-token-{u}")).unwrap();
        std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        let iid = IdentityId(format!("user-{u}"));
        idents.insert(
            iid.clone(),
            BbdcIdentity {
                secret: SecretRef::File(p),
                role: IdentityRole::User,
                auth: RestAuth::Bearer,
                username: Some(u.into()),
                token_id: None,
                scopes: vec!["REPO_READ".into()],
                git_auth: GitAuth::Bearer,
            },
        );
        users.insert(u.to_string(), iid);
    }
    let host = BbdcHost::new(host_id.clone(), replay.clone(), idents, cfg).unwrap();
    Fx {
        dir,
        replay,
        host,
        id: Identity {
            id: sid,
            host: host_id,
        },
        users,
    }
}

fn cfg() -> BbdcConfig {
    BbdcConfig {
        public_access: true,
        page_limit: 3,
        max_pages: 20,
        ..BbdcConfig::default()
    }
}

fn fx() -> Fx {
    fx_with(replay(), cfg(), None)
}

/// An `Fx` whose inventory was listed once (locations known).
fn listed(t: ReplayTransport, cfg: BbdcConfig) -> Fx {
    let f = fx_with(t, cfg, None);
    all_repos(&f.host, &f.id);
    f
}

fn repo(n: u32) -> HostRepoId {
    HostRepoId::new(n.to_string()).unwrap()
}

fn rkey(n: u32) -> RepoKey {
    RepoKey::new(HostId::new("bbdc").unwrap(), repo(n))
}

fn class<T: std::fmt::Debug>(r: Result<T, HostError>) -> ErrorClass {
    r.expect_err("expected an error").class()
}

fn other(s: &str) -> LossReason {
    LossReason::Other(s.into())
}

/// Tokens travel only in the Authorization header, never in the URL.
fn assert_clean_requests(f: &Fx) {
    for r in f.replay.log() {
        let q = r.path_and_query.to_ascii_lowercase();
        assert!(
            !q.contains("token-value") && !q.contains("user-token"),
            "{q}"
        );
        let auth = r.header("Authorization").map(|h| h.expose().to_string());
        assert!(
            auth.as_deref() == Some(&format!("Bearer {SYNC_TOKEN}"))
                || auth
                    .as_deref()
                    .is_some_and(|a| a.starts_with("Bearer user-token-")),
            "{auth:?}"
        );
        assert!(!format!("{r:?}").contains("token-value"));
        assert!(!format!("{r:?}").contains("user-token-"));
    }
}

#[test]
fn stand_matrix_matches_expected_tsv() {
    let f = fx();
    let expected = parse_expected(include_str!("fixtures/gitea/expected.tsv")).unwrap();
    assert!(
        expected
            .iter()
            .filter(|r| r.applies_to("bitbucket") && r.r#ref == "*")
            .count()
            >= 8
    );
    let bad = bbdc_matrix_mismatches(
        &f.host,
        &f.id,
        &expected,
        &[loss::GLOBAL_IMPLIED, loss::PERSONAL_OWNER],
        &f.users,
    );
    assert!(bad.is_empty(), "{bad:#?}");
    assert!(f.replay.misses().is_empty(), "{:?}", f.replay.misses());
    assert_clean_requests(&f);
    // User-centric listings went out with the user's own token.
    assert!(f.replay.log().iter().any(|r| {
        r.header("Authorization").map(|h| h.expose()) == Some("Bearer user-token-carol")
    }));
}

#[test]
fn matrix_assertion_catches_a_leak_and_a_silent_drop() {
    // Leak: the union grants erin on core-api but the host does not list it.
    let mut t = replay();
    t.add(
        key("/rest/api/latest/projects/ACME/repos/core-api/permissions/users?start=0&limit=3"),
        json(
            200,
            serde_json::json!({"start": 0, "isLastPage": true, "values": [
                {"user": {"id": 6, "name": "erin", "slug": "erin", "active": true}, "permission": "REPO_READ"}]}),
        ),
    );
    let f = fx_with(t, cfg(), None);
    let expected = parse_expected(include_str!("fixtures/gitea/expected.tsv")).unwrap();
    let bad = bbdc_matrix_mismatches(
        &f.host,
        &f.id,
        &expected,
        &[
            loss::GLOBAL_IMPLIED,
            loss::PERSONAL_OWNER,
            loss::SEARCH_DIVERGENCE,
        ],
        &f.users,
    );
    assert!(
        bad.iter().any(|b| b.contains("core-api: readers")),
        "{bad:#?}"
    );
    assert!(
        bad.iter()
            .any(|b| b.contains("user erin") && b.contains("(leak)")),
        "{bad:#?}"
    );
}

#[test]
fn inventory_lists_all_states_and_builds_clone_urls_from_the_origin() {
    let f = fx();
    let repos = all_repos(&f.host, &f.id);
    assert_eq!(repos.len(), 11, "four pages of 3, nothing dropped");
    let by = |n: &str| repos.iter().find(|m| m.repo_id == n).unwrap().clone();
    let core = by("bbdc/ACME/core-api");
    assert_eq!(core.key.repo.as_str(), "101");
    assert_eq!(core.clone_url, format!("{ORIGIN}/scm/acme/core-api.git"));
    assert_eq!(core.visibility, Visibility::Private);
    assert_eq!(core.default_branch, None);
    assert!(f.host.head_is_authoritative(&core));
    assert!(!f.host.skip_reconcile(&core));
    assert!(
        by("bbdc/ACME/attic").archived,
        "archived=ALL keeps archived repos"
    );
    let off = by("bbdc/ACME/offline-svc");
    assert!(off.disabled && f.host.skip_reconcile(&off));
    assert_eq!(by("bbdc/ACME/oss-tool").visibility, Visibility::Public);
    // Personal repos are listed; the branch policy excludes them by default.
    let fork = by("bbdc/~BOB/bob-fork");
    assert_eq!(fork.fork_of, Some(rkey(101)));
    assert_eq!(fork.clone_url, format!("{ORIGIN}/scm/~bob/bob-fork.git"));
    for m in &repos {
        assert!(!m.clone_url.contains("evil"));
        assert_eq!(f.host.git_remote(m, &f.id).unwrap().url, m.clone_url);
    }
    let mut forged = core.clone();
    forged.clone_url = "https://evil.example.test/scm/acme/core-api.git".into();
    assert!(f.host.git_remote(&forged, &f.id).is_err());
    forged.clone_url = format!("{ORIGIN}/scm/acme/../x.git");
    assert!(f.host.git_remote(&forged, &f.id).is_err());
    forged.clone_url = format!("{ORIGIN}/acme/core-api.git");
    assert!(f.host.git_remote(&forged, &f.id).is_err());
    let log = f.replay.log();
    assert!(log[0].path_and_query.contains("archived=ALL"));
}

fn page(start: u64, last: Option<bool>, next: Option<u64>, values: serde_json::Value) -> Response {
    let mut p = serde_json::json!({"start": start, "values": values, "limit": 3});
    if let Some(l) = last {
        p["isLastPage"] = l.into();
    }
    if let Some(n) = next {
        p["nextPageStart"] = n.into();
    }
    json(200, p)
}

/// A response as BBDC answers it for account `id` (`X-AUSERID`).
fn as_user(mut r: Response, id: i64) -> Response {
    r.headers.push(("X-AUSERID".into(), id.to_string()));
    r
}

fn repo_json(id: i64, slug: &str) -> serde_json::Value {
    serde_json::json!({"id": id, "slug": slug, "project": {"id": 1, "key": "ACME", "type": "NORMAL"}})
}

#[test]
fn paging_anomalies_fail_the_listing_never_shorten_it() {
    // Pages overlap by one: page 2 is asked at nextPageStart - 1 and must
    // begin with page 1's last repo (103).
    let p2 = "/rest/api/latest/repos?archived=ALL&start=2&limit=3";
    let r103 = {
        let r = t_get(&replay(), &key(p2));
        let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
        v["values"][0].clone()
    };
    assert_eq!(r103["id"], 103);
    let x = repo_json(150, "x");
    let cases: Vec<(&str, Response)> = vec![
        (
            "isLastPage missing",
            page(2, None, Some(5), serde_json::json!([r103, x])),
        ),
        (
            "empty non-last page",
            page(2, Some(false), Some(5), serde_json::json!([])),
        ),
        (
            "only the overlap on a non-last page",
            page(2, Some(false), Some(5), serde_json::json!([r103])),
        ),
        (
            "next does not advance past the overlap",
            page(2, Some(false), Some(3), serde_json::json!([r103, x])),
        ),
        (
            "next missing",
            page(2, Some(false), None, serde_json::json!([r103, x])),
        ),
        (
            "wrong echoed start",
            page(0, Some(true), None, serde_json::json!([r103, x])),
        ),
        (
            "repeat with other content",
            page(
                2,
                Some(true),
                None,
                serde_json::json!([r103, repo_json(101, "renamed")]),
            ),
        ),
        (
            // A repo before the cursor was deleted: the window shifted and
            // 104 would have been skipped.
            "shifted window",
            page(2, Some(true), None, serde_json::json!([x])),
        ),
        ("server error mid-way", status(500)),
        (
            "bad json",
            Response {
                status: 200,
                headers: vec![],
                body: b"{".to_vec(),
            },
        ),
    ];
    for (name, resp) in cases {
        let mut t = replay();
        t.add(key(p2), resp);
        let f = fx_with(t, cfg(), None);
        let first = block_on(f.host.list_repos(&f.id, None)).unwrap();
        let err = block_on(f.host.list_repos(&f.id, first.next)).expect_err(name);
        assert!(
            matches!(err.class(), ErrorClass::Protocol | ErrorClass::Transient),
            "{name}: {err:?}"
        );
    }
    // The page cap fails too.
    let f = fx_with(
        replay(),
        BbdcConfig {
            max_pages: 2,
            ..cfg()
        },
        None,
    );
    let p1 = block_on(f.host.list_repos(&f.id, None)).unwrap();
    let p2 = block_on(f.host.list_repos(&f.id, p1.next)).unwrap();
    assert!(block_on(f.host.list_repos(&f.id, p2.next)).is_err());
    // Forged tokens are refused: no last id, or one never listed.
    for tok in ["0:5", "2:1", "2:1:999", "2:1:103:x"] {
        let tok = lanternfish_scm::host::PageToken(tok.into());
        assert!(block_on(f.host.list_repos(&f.id, Some(tok))).is_err());
    }
}

/// A persisted inventory token resumes on a fresh host (after a restart),
/// and an insertion before the cursor (duplicates, never a skip) is
/// accepted.
#[test]
fn inventory_tokens_resume_after_a_restart_and_tolerate_insertions() {
    let f = fx();
    let first = block_on(f.host.list_repos(&f.id, None)).unwrap();
    let tok = first.next.clone().unwrap();
    let fresh = fx();
    let page2 = block_on(fresh.host.list_repos(&fresh.id, Some(tok))).unwrap();
    let ids = |p: &lanternfish_scm::host::Page<lanternfish_scm::model::RepoMeta>| {
        p.items
            .iter()
            .map(|m| m.key.repo.as_str().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&page2), vec!["104", "105"]);

    let p0 = "/rest/api/latest/repos?archived=ALL&start=0&limit=3";
    let p2 = "/rest/api/latest/repos?archived=ALL&start=2&limit=3";
    let vals = |p: &str| -> Vec<serde_json::Value> {
        let r = t_get(&replay(), &key(p));
        let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
        v["values"].as_array().unwrap().clone()
    };
    let (v0, v2) = (vals(p0), vals(p2));
    // A repo was created before the cursor: page 2 now starts one earlier
    // (102, 103, 104).
    let mut t = replay();
    t.add(
        key(p2),
        page(
            2,
            Some(true),
            None,
            serde_json::json!([v0[1], v2[0], v2[1]]),
        ),
    );
    let f = fx_with(t, cfg(), None);
    let first = block_on(f.host.list_repos(&f.id, None)).unwrap();
    let page2 = block_on(f.host.list_repos(&f.id, first.next)).unwrap();
    assert_eq!(ids(&page2), vec!["104"]);
    // An entry before the overlap that was never listed is a shift.
    let mut t = replay();
    t.add(
        key(p2),
        page(
            2,
            Some(true),
            None,
            serde_json::json!([repo_json(150, "x"), v2[0], v2[1]]),
        ),
    );
    let f = fx_with(t, cfg(), None);
    let first = block_on(f.host.list_repos(&f.id, None)).unwrap();
    assert!(block_on(f.host.list_repos(&f.id, first.next)).is_err());
}

/// The same overlap guards `collect`: a user listing whose window shifted
/// fails (Transient) instead of coming back complete and short, which
/// would read as deny evidence (review finding).
#[test]
fn a_shifted_user_listing_fails_instead_of_suspending() {
    let k0 = ReplayKey {
        method: Method::Get,
        path_and_query: "/rest/api/latest/repos?archived=ALL&start=0&limit=3".into(),
        sudo: Some("user:alice".into()),
    };
    let first = t_get(&replay(), &k0);
    let mut k1 = k0.clone();
    k1.path_and_query = next_page_path(&first);
    let mut second = t_get(&replay(), &k1);
    let mut v: serde_json::Value = serde_json::from_slice(&second.body).unwrap();
    // The repo before the cursor is gone: page 2 starts one later.
    v["values"].as_array_mut().unwrap().remove(0);
    second.body = serde_json::to_vec(&v).unwrap();
    let mut t = replay();
    t.add(k1, second);
    let f = listed(t, cfg());
    let e = block_on(f.host.sync_perms_user(&handle(&f, "alice", "2"))).unwrap_err();
    assert_eq!(e.class(), ErrorClass::Transient, "{e:?}");
    // Unchanged, the same listing is complete.
    let f = listed(replay(), cfg());
    assert!(
        block_on(f.host.sync_perms_user(&handle(&f, "alice", "2")))
            .unwrap()
            .complete
    );
}

#[test]
fn repo_lookup_needs_a_known_location_and_the_same_id() {
    let f = fx();
    // No listing yet: unknown, not gone.
    assert_eq!(
        class(block_on(f.host.get_repo(&f.id, &repo(101)))),
        ErrorClass::Transient
    );
    // A stored record seeds the location after a restart.
    let mut m = lanternfish_scm::model::RepoMeta {
        key: rkey(101),
        repo_id: "bbdc/ACME/core-api".into(),
        clone_url: String::new(),
        default_branch: None,
        visibility: Visibility::Private,
        archived: false,
        disabled: false,
        fork_of: None,
        repository_access_private: false,
        guest_audience: Default::default(),
        etag: None,
        updated_at: None,
    };
    assert!(f.host.remember(&m));
    assert_eq!(
        block_on(f.host.get_repo(&f.id, &repo(101)))
            .unwrap()
            .repo_id,
        "bbdc/ACME/core-api"
    );
    m.repo_id = "bbdc/ACME/../etc".into();
    assert!(!f.host.remember(&m));

    let mut t = replay();
    t.add(
        key("/rest/api/latest/projects/ACME/repos/core-api"),
        status(404),
    );
    t.add(
        key("/rest/api/latest/projects/ACME/repos/web-app"),
        json(200, repo_json(999, "web-app")),
    );
    let f = listed(t, cfg());
    let e = block_on(f.host.get_repo(&f.id, &repo(101))).unwrap_err();
    assert!(
        matches!(
            e,
            HostError::ResourceGone {
                confirmed: false,
                ..
            }
        ),
        "{e:?}"
    );
    // The location now names another repo: ours moved; unconfirmed.
    let e = block_on(f.host.get_repo(&f.id, &repo(102))).unwrap_err();
    assert!(
        matches!(
            e,
            HostError::ResourceGone {
                confirmed: false,
                ..
            }
        ),
        "{e:?}"
    );
    assert_eq!(
        block_on(f.host.default_branch(&f.id, &repo(101))).unwrap(),
        Some("refs/heads/main".into())
    );
}

fn subjects(s: &lanternfish_scm::model::PermSnapshot) -> Vec<Subject> {
    s.grants.iter().map(|g| g.subject.clone()).collect()
}

#[test]
fn repo_snapshot_is_the_explicit_union() {
    let f = listed(replay(), cfg());
    let s = block_on(f.host.sync_perms_repo(&f.id, &repo(101))).unwrap();
    assert_eq!(subjects(&s), vec![Subject::Group("core-devs".into())]);
    assert!(!s.complete, "a global admin exists");
    assert_eq!(s.lossy, vec![other(loss::GLOBAL_IMPLIED)]);
    assert_eq!(s.visibility, Some(Visibility::Private));
    let s = block_on(f.host.sync_perms_repo(&f.id, &repo(104))).unwrap();
    assert_eq!(
        subjects(&s),
        vec![Subject::Account("5".into())],
        "dave by id"
    );
    let s = block_on(f.host.sync_perms_repo(&f.id, &repo(106))).unwrap();
    assert_eq!(subjects(&s), vec![Subject::AllAuthenticated]);
    assert_eq!(s.visibility, Some(Visibility::Internal));
    let s = block_on(f.host.sync_perms_repo(&f.id, &repo(108))).unwrap();
    assert_eq!(subjects(&s), vec![Subject::Anonymous]);
    assert_eq!(s.visibility, Some(Visibility::Public));
    let s = block_on(f.host.sync_perms_repo(&f.id, &repo(111))).unwrap();
    assert!(s.grants.is_empty());
    assert!(s.lossy.contains(&other(loss::PERSONAL_OWNER)));

    // Licensed-user evidence: gina is licensed but deactivated.
    let site = block_on(f.host.site_accounts(&f.id.id)).unwrap();
    assert!(site.licensed_active.contains(&2) && !site.licensed_active.contains(&8));
    assert_eq!(site.admins.iter().copied().collect::<Vec<_>>(), vec![1]);

    // Project-level answers are fetched once per project per sweep.
    let n = |f: &Fx| {
        f.replay
            .log()
            .iter()
            .filter(|r| {
                r.path_and_query
                    .contains("/projects/ACME/permissions/PROJECT_READ/all")
            })
            .count()
    };
    block_on(f.host.sync_perms_repo(&f.id, &repo(102))).unwrap();
    assert_eq!(n(&f), 1);
    f.host.begin_sweep();
    block_on(f.host.sync_perms_repo(&f.id, &repo(102))).unwrap();
    assert_eq!(n(&f), 2);
}

#[test]
fn public_without_the_operator_declaration_grants_nothing() {
    let f = listed(
        replay(),
        BbdcConfig {
            public_access: false,
            ..cfg()
        },
    );
    let s = block_on(f.host.sync_perms_repo(&f.id, &repo(108))).unwrap();
    assert!(s.grants.is_empty());
    assert!(!s.complete && s.lossy.contains(&other(loss::PUBLIC_UNDECLARED)));
    assert_eq!(s.visibility, Some(Visibility::Internal));
}

#[test]
fn without_global_admins_a_snapshot_is_complete() {
    let mut t = replay();
    t.add(
        key("/rest/api/latest/admin/permissions/users?start=0&limit=3"),
        page(0, Some(true), None, serde_json::json!([])),
    );
    let f = listed(t, cfg());
    let s = block_on(f.host.sync_perms_repo(&f.id, &repo(101))).unwrap();
    assert!(s.complete && s.lossy.is_empty(), "{:?}", s.lossy);
}

#[test]
fn search_and_unknown_levels_never_grant() {
    let base = "/rest/api/latest/projects/ACME/repos/ops-secrets/permissions";
    let mut t = replay();
    t.add(
        key(&format!("{base}/search?permission=REPO_READ")),
        json(
            200,
            serde_json::json!({"isLastPage": true, "values": [
                {"user": {"id": 5, "name": "dave", "slug": "dave"}, "permission": "REPO_WRITE"},
                {"user": {"id": 6, "name": "erin", "slug": "erin"}, "permission": "REPO_READ"}]}),
        ),
    );
    t.add(
        key("/rest/api/latest/projects/ACME/repos/legacy/permissions/search?permission=REPO_READ"),
        json(200, serde_json::json!({"surprise": true})),
    );
    t.add(
        key("/rest/api/latest/projects/ACME/repos/attic/permissions/users?start=0&limit=3"),
        page(
            0,
            Some(true),
            None,
            serde_json::json!([{"user": {"id": 7, "name": "frank", "slug": "frank"}, "permission": "PROJECT_VIEW"}]),
        ),
    );
    let f = listed(t, cfg());
    let s = block_on(f.host.sync_perms_repo(&f.id, &repo(104))).unwrap();
    assert_eq!(
        subjects(&s),
        vec![Subject::Account("5".into())],
        "erin not granted"
    );
    assert!(s.lossy.contains(&other(loss::SEARCH_DIVERGENCE)));
    let s = block_on(f.host.sync_perms_repo(&f.id, &repo(105))).unwrap();
    assert!(s.grants.is_empty());
    assert!(s.lossy.contains(&other(loss::SEARCH_UNREADABLE)));
    let s = block_on(f.host.sync_perms_repo(&f.id, &repo(109))).unwrap();
    assert!(!subjects(&s).contains(&Subject::Account("7".into())));
    assert!(s.lossy.contains(&other(loss::LEVEL_UNVERIFIED)));
}

/// A deactivated or unlicensed account still listed in repo permissions
/// or group members never gets a grant (review finding: offboarding by
/// deactivation left direct grants current forever, because the user's
/// own 401 is a credential failure, never deny evidence).
#[test]
fn deactivated_and_unlicensed_accounts_are_never_granted() {
    let base = "/rest/api/latest/projects/ACME/repos/ops-secrets/permissions";
    let u = |id: i64, n: &str| serde_json::json!({"id": id, "name": n, "slug": n});
    let mut t = replay();
    // dave (active, licensed), gina (8: deactivated), 99 (not in
    // /admin/users at all).
    t.add(
        key(&format!("{base}/users?start=0&limit=3")),
        page(
            0,
            Some(true),
            None,
            serde_json::json!([
                {"user": u(5, "dave"), "permission": "REPO_WRITE"},
                {"user": u(8, "gina"), "permission": "REPO_READ"},
                {"user": u(99, "ghost"), "permission": "REPO_READ"}]),
        ),
    );
    t.add(
        key(&format!("{base}/search?permission=REPO_READ")),
        json(
            200,
            serde_json::json!({"isLastPage": true, "values": [
                {"user": u(5, "dave"), "permission": "REPO_WRITE"},
                {"user": u(8, "gina"), "permission": "REPO_READ"}]}),
        ),
    );
    // gina is still a member of web-devs.
    t.add(
        key("/rest/api/latest/admin/groups/more-members?context=web-devs&start=0&limit=3"),
        page(
            0,
            Some(true),
            None,
            serde_json::json!([u(4, "carol"), u(8, "gina"), u(7, "frank")]),
        ),
    );
    let f = listed(t, cfg());
    let s = block_on(f.host.sync_perms_repo(&f.id, &repo(104))).unwrap();
    assert_eq!(
        subjects(&s),
        vec![Subject::Account("5".into())],
        "leak: a deactivated or unknown account was granted"
    );
    // gina is a known, deactivated account: a correct deny, so no search
    // divergence; the unknown account is disclosed.
    assert!(
        !s.lossy.contains(&other(loss::SEARCH_DIVERGENCE)),
        "{:?}",
        s.lossy
    );
    assert!(s.lossy.contains(&other(loss::ACCOUNT_UNKNOWN)));
    let g = lanternfish_scm::model::HostGroup {
        host: f.host.id().clone(),
        group: "web-devs".into(),
    };
    let gs = block_on(f.host.expand_group(&f.id, &g)).unwrap();
    assert_eq!(gs.members, vec!["4", "7"], "gina is not a reading member");

    // A user-scope snapshot of a deactivated account is deny evidence.
    let site = block_on(f.host.site_accounts(&f.id.id)).unwrap();
    let snap_of = |acct: &str| lanternfish_scm::model::PermSnapshot {
        scope: lanternfish_scm::model::SnapshotScope::User {
            account: HostAccount {
                host: f.host.id().clone(),
                account: acct.into(),
            },
        },
        as_of: UnixMillis(1),
        granularity: lanternfish_scm::model::Granularity::Repo,
        grants: vec![lanternfish_scm::model::Grant {
            subject: Subject::Account(acct.into()),
            unit: AclUnit::Repo { repo: rkey(104) },
            level: None,
            evidence_as_of: None,
        }],
        visibility: None,
        complete: true,
        lossy: vec![],
        identity: IdentityId("user-x".into()),
    };
    assert_eq!(
        inactive_evidence(&snap_of("8"), &site),
        vec![(
            AclUnit::Repo { repo: rkey(104) },
            Subject::Account("8".into())
        )]
    );
    assert!(inactive_evidence(&snap_of("5"), &site).is_empty());
}

#[test]
fn unreadable_permissions_unsync_the_repo() {
    let repo_users =
        "/rest/api/latest/projects/ACME/repos/core-api/permissions/users?start=0&limit=3";
    let proj = "/rest/api/latest/projects/ACMEINT/permissions/PROJECT_READ/all";
    let mut t = replay();
    t.add(key(repo_users), status(403));
    t.add(key(proj), status(401));
    let f = listed(t, cfg());
    for n in [101, 106] {
        let e = block_on(f.host.sync_perms_repo(&f.id, &repo(n))).unwrap_err();
        assert!(
            matches!(&e, HostError::PermsUnreadable { resource: lanternfish_scm::error::ResourceRef::Repo { repo: r } } if r == &rkey(n)),
            "{n}: {e:?}"
        );
        assert!(e.class().effect().unsync_repo);
    }

    // Applied to the store: unsynced, denied to everyone, perms pending.
    use lanternfish_scm::store::{HostRecord, PermState, RepoState, Store};
    let mut st = Store::open(&f.dir.path().join("scm/state.sqlite")).unwrap();
    st.upsert_host(
        &HostRecord {
            id: f.host.id().clone(),
            base_url: ORIGIN.into(),
            caps: f.host.caps().clone(),
            guard_mode: Default::default(),
        },
        UnixMillis(1),
    )
    .unwrap();
    let meta101 = block_on(f.host.get_repo(&f.id, &repo(101))).unwrap();
    st.upsert_repo(&meta101, UnixMillis(2)).unwrap();
    // An earlier good snapshot (before the sync user lost its rights).
    let mut s101 = block_on(f.host.sync_perms_repo(&f.id, &repo(102))).unwrap();
    s101.scope = lanternfish_scm::model::SnapshotScope::Repo { repo: rkey(101) };
    for g in &mut s101.grants {
        g.unit = AclUnit::Repo { repo: rkey(101) };
    }
    let ok = lanternfish_scm::guard::assess(
        &Default::default(),
        &lanternfish_scm::guard::SweepObservation {
            covered: 10,
            ..Default::default()
        },
    );
    st.commit_perm_snapshot(&s101, &ok, None, UnixMillis(3))
        .unwrap();
    assert_eq!(
        st.repo(&rkey(101)).unwrap().unwrap().perm_state,
        PermState::Ok
    );
    let e = block_on(f.host.sync_perms_repo(&f.id, &repo(101))).unwrap_err();
    if e.class().effect().unsync_repo {
        st.set_repo_state(
            &rkey(101),
            RepoState::Unsynced,
            "perms unreadable",
            UnixMillis(4),
        )
        .unwrap();
    }
    let rec = st.repo(&rkey(101)).unwrap().unwrap();
    assert_eq!(
        (rec.state, rec.perm_state),
        (RepoState::Unsynced, PermState::Pending)
    );
}

fn handle(f: &Fx, u: &str, account: &str) -> UserCredHandle {
    UserCredHandle {
        identity: f.users[u].clone(),
        account: HostAccount {
            host: f.host.id().clone(),
            account: account.into(),
        },
    }
}

#[test]
fn user_listing_is_host_evaluated_and_never_impersonated() {
    let f = listed(replay(), cfg());
    let s = block_on(f.host.sync_perms_user(&handle(&f, "erin", "6"))).unwrap();
    let got: Vec<_> = s.grants.iter().map(|g| g.unit.repo().clone()).collect();
    assert_eq!(got, vec![rkey(106), rkey(107), rkey(108)]);
    assert!(s.complete);
    let last = f.replay.log().pop().unwrap();
    assert_eq!(
        last.header("Authorization").map(|h| h.expose()),
        Some("Bearer user-token-erin")
    );
    assert!(last.header("Sudo").is_none());

    // The sync identity is not a delegated user token.
    let h = UserCredHandle {
        identity: f.id.id.clone(),
        account: HostAccount {
            host: f.host.id().clone(),
            account: "6".into(),
        },
    };
    assert_eq!(
        class(block_on(f.host.sync_perms_user(&h))),
        ErrorClass::CredentialFailure
    );
    // A non-numeric account is refused.
    assert!(block_on(f.host.sync_perms_user(&handle(&f, "erin", "erin"))).is_err());
}

/// A delegated token paired with the wrong account is that credential's
/// failure, never a grant to the paired account (review finding: erin's
/// token paired with dave's id granted dave erin's repos).
#[test]
fn a_token_paired_with_another_account_grants_nothing() {
    let f = listed(replay(), cfg());
    let e = block_on(f.host.sync_perms_user(&handle(&f, "erin", "5"))).unwrap_err();
    assert!(
        matches!(&e, HostError::CredentialFailure { identity, detail }
            if identity == &f.users["erin"] && detail.contains("account 6")),
        "{e:?}"
    );
    // A server that does not name the account cannot bind the token.
    let mut t = replay();
    t.add(
        ReplayKey {
            method: Method::Get,
            path_and_query: "/rest/api/latest/repos?archived=ALL&start=0&limit=3".into(),
            sudo: Some("user:erin".into()),
        },
        page(
            0,
            Some(true),
            None,
            serde_json::json!([repo_json(106, "handbook")]),
        ),
    );
    let f = listed(t, cfg());
    assert_eq!(
        class(block_on(f.host.sync_perms_user(&handle(&f, "erin", "6")))),
        ErrorClass::CredentialFailure
    );
    // A later page answered for another account fails the whole listing.
    let mut t = replay();
    let p2 = ReplayKey {
        method: Method::Get,
        path_and_query: "/rest/api/latest/repos?archived=ALL&start=0&limit=3".into(),
        sudo: Some("user:alice".into()),
    };
    let first = t_get(&replay(), &p2);
    let mut second_key = p2.clone();
    second_key.path_and_query = next_page_path(&first);
    let mut second = t_get(&replay(), &second_key);
    second.headers = vec![("X-AUSERID".into(), "3".into())];
    t.add(second_key, second);
    let f = listed(t, cfg());
    assert_eq!(
        class(block_on(f.host.sync_perms_user(&handle(&f, "alice", "2")))),
        ErrorClass::CredentialFailure
    );
}

/// The recorded answer for `k` in a transport.
fn t_get(t: &ReplayTransport, k: &ReplayKey) -> Response {
    use lanternfish_scm::http::{HeaderValue, Request, Transport};
    let mut req = Request::get(k.path_and_query.clone());
    if let Some(label) = k.sudo.as_deref().and_then(|s| s.strip_prefix("user:")) {
        req.headers.push((
            "Authorization".into(),
            HeaderValue::sensitive(format!("Bearer user-token-{label}")),
        ));
    }
    let r = block_on(t.send(req)).unwrap();
    assert_eq!(r.status, 200, "{k:?} not recorded");
    r
}

/// The path of the page after `r` in the `/repos` listing.
fn next_page_path(r: &Response) -> String {
    let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
    let n = v["nextPageStart"].as_u64().expect("not the last page");
    format!(
        "/rest/api/latest/repos?archived=ALL&start={}&limit=3",
        n - 1
    )
}

#[test]
fn user_credential_failures_stay_with_that_user() {
    let mut t = replay();
    let p = ReplayKey {
        method: Method::Get,
        path_and_query: "/rest/api/latest/repos?archived=ALL&start=0&limit=3".into(),
        sudo: Some("user:frank".into()),
    };
    t.add(p.clone(), status(401));
    let mut p2 = p;
    p2.sudo = Some("user:erin".into());
    t.add(p2, status(403));
    let f = listed(t, cfg());
    for (u, a) in [("frank", "7"), ("erin", "6")] {
        let e = block_on(f.host.sync_perms_user(&handle(&f, u, a))).unwrap_err();
        assert!(
            matches!(&e, HostError::CredentialFailure { identity, .. } if identity == &f.users[u]),
            "{u}: {e:?}"
        );
    }
}

#[test]
fn missing_repo_read_scope_is_a_credential_failure() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("t");
    std::fs::write(&p, "user-token-dave").unwrap();
    std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let mut f = fx();
    let iid = IdentityId("user-dave-narrow".into());
    let mut idents = BTreeMap::from([(f.id.id.clone(), sync_ident(dir.path()))]);
    idents.insert(
        iid.clone(),
        BbdcIdentity {
            secret: SecretRef::File(p),
            role: IdentityRole::User,
            auth: RestAuth::Bearer,
            username: None,
            token_id: None,
            scopes: vec!["PUBLIC_REPOS".into()],
            git_auth: GitAuth::Bearer,
        },
    );
    f.host = BbdcHost::new(f.host.id().clone(), f.replay.clone(), idents, cfg()).unwrap();
    let h = UserCredHandle {
        identity: iid,
        account: HostAccount {
            host: f.host.id().clone(),
            account: "5".into(),
        },
    };
    assert_eq!(
        class(block_on(f.host.sync_perms_user(&h))),
        ErrorClass::CredentialFailure
    );
}

#[test]
fn a_complete_user_listing_suspends_an_omitted_direct_grant() {
    let mut t = replay();
    // dave's own listing no longer shows ops-secrets (deactivated or
    // unlicensed but still named in the repo permissions, §16 N2).
    let dave = "/rest/api/latest/repos?archived=ALL&start=0&limit=3";
    t.add(
        ReplayKey {
            method: Method::Get,
            path_and_query: dave.into(),
            sudo: Some("user:dave".into()),
        },
        as_user(
            page(
                0,
                Some(true),
                None,
                serde_json::json!([repo_json(102, "web-app")]),
            ),
            5,
        ),
    );
    let f = listed(t, cfg());
    let user = block_on(f.host.sync_perms_user(&handle(&f, "dave", "5"))).unwrap();
    let repo_snaps: Vec<_> = [102, 104]
        .iter()
        .map(|n| block_on(f.host.sync_perms_repo(&f.id, &repo(*n))).unwrap())
        .collect();
    assert_eq!(
        deny_evidence(&user, &repo_snaps),
        vec![(
            AclUnit::Repo { repo: rkey(104) },
            Subject::Account("5".into())
        )]
    );
}

#[test]
fn unknown_repos_in_a_user_listing_are_discovery_hints_not_grants() {
    let mut t = replay();
    t.add(
        ReplayKey {
            method: Method::Get,
            path_and_query: "/rest/api/latest/repos?archived=ALL&start=0&limit=3".into(),
            sudo: Some("user:erin".into()),
        },
        as_user(
            page(
                0,
                Some(true),
                None,
                serde_json::json!([repo_json(106, "handbook"), repo_json(777, "new-repo")]),
            ),
            6,
        ),
    );
    let f = listed(t, cfg());
    let s = block_on(f.host.sync_perms_user(&handle(&f, "erin", "6"))).unwrap();
    assert_eq!(s.grants.len(), 1);
    assert_eq!(
        f.host.take_discovered().into_iter().collect::<Vec<_>>(),
        vec![777]
    );
}

#[test]
fn a_cold_location_cache_never_claims_a_complete_user_listing() {
    // No inventory listing yet (a restart): every listed repo is unknown.
    let f = fx();
    let s = block_on(f.host.sync_perms_user(&handle(&f, "dave", "5"))).unwrap();
    assert!(s.grants.is_empty());
    assert!(!s.complete && s.lossy == vec![other(loss::UNKNOWN_LISTED)]);
    let g = listed(replay(), cfg());
    let repo_snaps = vec![block_on(g.host.sync_perms_repo(&g.id, &repo(104))).unwrap()];
    assert!(
        deny_evidence(&s, &repo_snaps).is_empty(),
        "no deny evidence from it"
    );
}

#[test]
fn search_errors_never_unsync_or_suspend() {
    let s = "/rest/api/latest/projects/ACME/repos/core-api/permissions/search?permission=REPO_READ";
    for code in [401, 403, 404, 400] {
        let mut t = replay();
        t.add(key(s), status(code));
        let f = listed(t, cfg());
        let snap = block_on(f.host.sync_perms_repo(&f.id, &repo(101))).unwrap();
        assert_eq!(
            subjects(&snap),
            vec![Subject::Group("core-devs".into())],
            "{code}"
        );
        assert!(
            snap.lossy.contains(&other(loss::SEARCH_UNREADABLE)),
            "{code}"
        );
    }
    let mut t = replay();
    t.add(key(s), status(503));
    let f = listed(t, cfg());
    assert_eq!(
        class(block_on(f.host.sync_perms_repo(&f.id, &repo(101)))),
        ErrorClass::Transient
    );
}

#[test]
fn a_listing_pass_does_not_narrow_a_committed_project_default_repo() {
    use lanternfish_scm::store::{HostRecord, PermState, Store};
    let f = listed(replay(), cfg());
    let mut st = Store::open(&f.dir.path().join("scm/state.sqlite")).unwrap();
    st.upsert_host(
        &HostRecord {
            id: f.host.id().clone(),
            base_url: ORIGIN.into(),
            caps: f.host.caps().clone(),
            guard_mode: Default::default(),
        },
        UnixMillis(1),
    )
    .unwrap();
    let ok = lanternfish_scm::guard::assess(
        &Default::default(),
        &lanternfish_scm::guard::SweepObservation {
            covered: 10,
            ..Default::default()
        },
    );
    for (n, t) in [(106u32, 2i64), (108, 2)] {
        let meta = block_on(f.host.get_repo(&f.id, &repo(n))).unwrap();
        st.upsert_repo(&meta, UnixMillis(t)).unwrap();
        let mut snap = block_on(f.host.sync_perms_repo(&f.id, &repo(n))).unwrap();
        snap.as_of = UnixMillis(t + 1);
        st.commit_perm_snapshot(&snap, &ok, None, UnixMillis(t + 2))
            .unwrap();
        assert_eq!(
            st.repo(&rkey(n)).unwrap().unwrap().perm_state,
            PermState::Ok,
            "{n}"
        );
        // The next T-meta pass upserts the same listing record.
        st.upsert_repo(&meta, UnixMillis(t + 10)).unwrap();
        assert_eq!(
            st.repo(&rkey(n)).unwrap().unwrap().perm_state,
            PermState::Ok,
            "{n}"
        );
    }
}

#[test]
fn groups_expand_lossily() {
    let f = listed(replay(), cfg());
    let g = lanternfish_scm::model::HostGroup {
        host: f.host.id().clone(),
        group: "web-devs".into(),
    };
    let s = block_on(f.host.expand_group(&f.id, &g)).unwrap();
    assert_eq!(s.members, vec!["4", "5", "7"]);
    assert!(!s.complete, "nesting is undocumented");
}

fn target(f: &Fx, secret: &str) -> ReceiverTarget {
    let p = f.dir.path().join("hook-secret");
    std::fs::write(&p, secret).unwrap();
    std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    ReceiverTarget {
        url: "https://lf.example.test/hooks/bbdc/t0k".into(),
        secret: Some(SecretRef::File(p)),
    }
}

fn sub(n: u32) -> Subscription {
    Subscription {
        id: format!("bbdc:hook:{n}"),
        host: HostId::new("bbdc").unwrap(),
        host_sub_id: Some(n.to_string()),
        scope: SubScope::Project("ACME".into()),
        target_url: Some("https://lf.example.test/hooks/bbdc/t0k".into()),
    }
}

#[test]
fn subscribe_needs_a_non_empty_secret_and_health_reads_statistics() {
    let f = fx();
    let scope = SubScope::Project("ACME".into());
    for s in ["", "\n"] {
        assert!(block_on(f.host.subscribe(&f.id, &scope, &target(&f, s))).is_err());
    }
    let mut no_secret = target(&f, "x");
    no_secret.secret = None;
    assert!(block_on(f.host.subscribe(&f.id, &scope, &no_secret)).is_err());
    assert!(
        f.replay.log().is_empty(),
        "nothing registered without a secret"
    );

    let s = block_on(
        f.host
            .subscribe(&f.id, &scope, &target(&f, "hook-secret-value")),
    )
    .unwrap();
    assert_eq!(s.host_sub_id.as_deref(), Some("11"));
    let req = f.replay.log().pop().unwrap();
    let body: serde_json::Value = serde_json::from_slice(req.body.as_ref().unwrap()).unwrap();
    assert_eq!(body["configuration"]["secret"], "hook-secret-value");
    assert_eq!(
        body["events"],
        serde_json::json!(["repo:refs_changed", "repo:modified"])
    );
    assert!(!req.path_and_query.contains("secret"));

    let h = |n| block_on(f.host.subscription_health(&f.id, &sub(n))).unwrap();
    assert_eq!(h(11), SubHealth::Healthy);
    assert!(
        matches!(h(12), SubHealth::Degraded(_)),
        "error newer than success"
    );
    assert_eq!(h(13), SubHealth::Missing);
    assert_eq!(h(14), SubHealth::Unmanaged);
    assert_eq!(h(15), SubHealth::Disabled { by_host: false });
    assert_eq!(h(16), SubHealth::Healthy, "no statistics yet (204)");
    assert!(matches!(h(17), SubHealth::Degraded(_)), "no refs_changed");

    let fp = fx_with(
        replay(),
        BbdcConfig {
            pr_events: true,
            ..cfg()
        },
        None,
    );
    block_on(fp.host.subscribe(&fp.id, &scope, &target(&fp, "s"))).unwrap();
    let body: serde_json::Value =
        serde_json::from_slice(fp.replay.log().pop().unwrap().body.as_ref().unwrap()).unwrap();
    let ev: Vec<String> = serde_json::from_value(body["events"].clone()).unwrap();
    assert!(ev.contains(&"pr:from_ref_updated".to_string()));
    assert!(!ev.contains(&"pr:to_ref_updated".to_string()));
}

fn delivery(key: Option<&str>, body: &str) -> Delivery {
    Delivery {
        subscription: "bbdc:hook:11".into(),
        headers: key
            .map(|k| vec![("X-Event-Key".to_string(), k.to_string())])
            .unwrap_or_default(),
        body_prefix: body.as_bytes().to_vec(),
        truncated: false,
    }
}

#[test]
fn hook_keys_become_hints_without_trusting_payload_tips() {
    let f = fx();
    let refs = |n: u32| Hint::Refs { repo: repo(n) };
    let unparsed = Hint::Unparsed {
        subscription: "bbdc:hook:11".into(),
    };
    let cases: Vec<(Option<&str>, &str, Vec<Hint>)> = vec![
        (
            Some("repo:refs_changed"),
            r#"{"eventKey":"repo:refs_changed","repository":{"id":101,"slug":"core-api"},"changes":[{"toHash":"ffff"}]}"#,
            vec![refs(101)],
        ),
        (
            Some("repo:modified"),
            r#"{"eventKey":"repo:modified","old":{"id":102},"new":{"id":102,"slug":"renamed"}}"#,
            vec![Hint::RepoLifecycle { repo: repo(102) }],
        ),
        (
            Some("pr:opened"),
            r#"{"pullRequest":{"fromRef":{"id":"refs/heads/x","repository":{"id":111}},"toRef":{"id":"refs/heads/main","repository":{"id":101}}}}"#,
            vec![refs(101), refs(111)],
        ),
        (Some("diagnostics:ping"), r#"{"test":true}"#, vec![]),
        // The docs mislabel keys [BD11]: an unknown key with a repo still hints.
        (
            Some("repo:secret_detected"),
            r#"{"repository":{"id":103}}"#,
            vec![refs(103)],
        ),
        (
            Some("project:modified"),
            r#"{"project":{"key":"ACME"}}"#,
            vec![],
        ),
        (
            Some("repo:refs_changed"),
            r#"{"repository":{"id":-1}}"#,
            vec![unparsed.clone()],
        ),
        (
            Some("repo:refs_changed"),
            "not json",
            vec![unparsed.clone()],
        ),
        (
            None,
            r#"{"eventKey":"repo:refs_changed","repository":{"id":104}}"#,
            vec![refs(104)],
        ),
    ];
    for (k, body, want) in cases {
        assert_eq!(f.host.parse_hint(&delivery(k, body)), want, "{k:?} {body}");
    }
    let mut d = delivery(Some("repo:refs_changed"), r#"{"repository":{"id":101}}"#);
    d.truncated = true;
    assert_eq!(f.host.parse_hint(&d), vec![unparsed]);
}

#[test]
fn signed_delivery_through_the_receiver() {
    let f = fx();
    let body = br#"{"eventKey":"repo:refs_changed","repository":{"id":101}}"#;
    let sig = format!("sha256={}", receiver::sign_hex(b"hook-secret-value", body));
    let header = match &f.host.caps().webhook_signature {
        lanternfish_scm::caps::SigScheme::HmacSha256 { header } => header.clone(),
        s => panic!("{s:?}"),
    };
    assert_eq!(header, "X-Hub-Signature");
    let secret = SecretRef::File({
        let p = f.dir.path().join("hs");
        std::fs::write(&p, "hook-secret-value").unwrap();
        std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        p
    })
    .resolve()
    .unwrap();
    let entry = SubEntry {
        id: "bbdc:hook:11".into(),
        host: f.host.id().clone(),
        verifier: Verifier::HmacSha256 { header, secret },
    };
    let headers = vec![
        ("X-Event-Key".to_string(), "repo:refs_changed".to_string()),
        ("X-Hub-Signature".to_string(), sig),
    ];
    let out = receiver::receive(
        f.host.id(),
        Some(&entry),
        &headers,
        &body[..],
        Limits::default(),
    );
    let d = out.delivery.unwrap();
    assert_eq!(f.host.parse_hint(&d), vec![Hint::Refs { repo: repo(101) }]);
}

#[test]
fn open_prs_count_only_same_repo_sources() {
    let f = listed(replay(), cfg());
    let p = block_on(f.host.list_prs(&f.id, &repo(101), None)).unwrap();
    let v: Vec<_> = p
        .items
        .iter()
        .map(|p| (p.source_ref.as_str(), p.same_repo))
        .collect();
    assert_eq!(
        v,
        vec![
            ("refs/heads/feature/login", true),
            ("refs/heads/bob/patch", false)
        ]
    );
}

#[test]
fn throttling_and_status_classes() {
    let mut t = replay();
    t.add(
        key("/rest/api/latest/projects/ACME/repos/core-api"),
        Response {
            status: 429,
            headers: vec![],
            body: vec![],
        },
    );
    t.add(
        key("/rest/api/latest/projects/ACME/repos/web-app"),
        status(503),
    );
    t.add(
        key("/rest/api/latest/projects/ACME/repos/shared-lib"),
        status(418),
    );
    let f = listed(t, cfg());
    let e = block_on(f.host.get_repo(&f.id, &repo(101))).unwrap_err();
    assert_eq!(
        e,
        HostError::Throttled {
            retry_after: None,
            bucket: BucketId("rest".into())
        },
        "no Retry-After: the caller applies throttle_default"
    );
    assert_eq!(
        f.host.drain_throttle(),
        vec![(BucketId("rest".into()), None)]
    );
    assert_eq!(
        class(block_on(f.host.get_repo(&f.id, &repo(102)))),
        ErrorClass::Transient
    );
    assert_eq!(
        class(block_on(f.host.get_repo(&f.id, &repo(103)))),
        ErrorClass::Protocol
    );
    let mut t = replay();
    t.add(
        key("/rest/api/latest/repos?archived=ALL&start=0&limit=3"),
        status(401),
    );
    let f = fx_with(t, cfg(), None);
    assert_eq!(
        class(block_on(f.host.list_repos(&f.id, None))),
        ErrorClass::CredentialFailure
    );
}

#[test]
fn one_rest_bucket_shared_with_git() {
    let f = fx();
    let b = f.host.default_buckets();
    assert_eq!(b.len(), 2);
    match &b[0].kind {
        lanternfish_scm::cost::BucketKind::TokenBucket {
            capacity,
            refill_per_s,
        } => assert_eq!((*capacity, *refill_per_s), (48.0, 4.0), "80% of 60 / 5 s⁻¹"),
        k => panic!("{k:?}"),
    }
    let rest = BucketId("rest".into());
    assert!(
        f.host
            .cost(&Op::Advertise)
            .0
            .iter()
            .any(|(b, _)| b == &rest)
    );
    assert!(
        f.host
            .cost(&Op::Fetch)
            .0
            .iter()
            .any(|(b, _)| b.0 == "scm-refs")
    );
    assert_eq!(f.host.cost(&Op::SyncPermsUser).0, vec![(rest, 1.0)]);
}

fn record(f: &Fx, role: IdentityRole, kind: CredKind, id: &IdentityId) -> CredentialRecord {
    let secret = match role {
        IdentityRole::Sync => SecretRef::File(f.dir.path().join("sync-token")),
        IdentityRole::User => SecretRef::File(f.dir.path().join("tok-alice")),
    };
    CredentialRecord {
        id: id.clone(),
        host: f.host.id().clone(),
        role,
        principal: None,
        kind,
        secret,
        scopes: if role == IdentityRole::User {
            vec!["REPO_READ".into()]
        } else {
            vec![]
        },
        expires_at: None,
    }
}

#[test]
fn credential_validation() {
    let f = fx();
    let sync = record(&f, IdentityRole::Sync, CredKind::HttpAccessToken, &f.id.id);
    let r = block_on(f.host.validate_credential(&sync)).unwrap();
    assert!(r.accepted, "{r:?}");
    assert_eq!(r.expires_at, Some(UnixMillis(4_102_444_800_000)));

    for kind in [
        CredKind::BasicAuth,
        CredKind::GroupOrProjectToken,
        CredKind::Pat,
    ] {
        let r =
            block_on(
                f.host
                    .validate_credential(&record(&f, IdentityRole::Sync, kind, &f.id.id)),
            )
            .unwrap();
        assert!(!r.accepted, "{kind:?}");
    }
    let alice = f.users["alice"].clone();
    let mut user = record(&f, IdentityRole::User, CredKind::OAuth, &alice);
    assert!(
        block_on(f.host.validate_credential(&user))
            .unwrap()
            .accepted
    );
    user.scopes = vec!["PUBLIC_REPOS".into()];
    assert!(
        !block_on(f.host.validate_credential(&user))
            .unwrap()
            .accepted
    );

    // Versions: 9.3 refused, 9.4 warned.
    for (v, ok) in [("9.3.2", false), ("9.4.7", true), ("10.6.0", true)] {
        let mut t = replay();
        t.add(
            key("/rest/api/latest/application-properties"),
            json(200, serde_json::json!({"version": v})),
        );
        let g = fx_with(t, cfg(), None);
        let r = block_on(g.host.validate_credential(&record(
            &g,
            IdentityRole::Sync,
            CredKind::HttpAccessToken,
            &g.id.id,
        )))
        .unwrap();
        assert_eq!(r.accepted, ok, "{v}: {r:?}");
        if ok {
            assert!(!r.warnings.is_empty(), "{v}");
        }
    }
    // Not a global admin: accepted with a warning.
    let mut t = replay();
    t.add(
        key("/rest/api/latest/admin/users?start=0&limit=1"),
        status(403),
    );
    let g = fx_with(t, cfg(), None);
    let r = block_on(g.host.validate_credential(&record(
        &g,
        IdentityRole::Sync,
        CredKind::HttpAccessToken,
        &g.id.id,
    )))
    .unwrap();
    assert!(r.accepted && r.warnings.iter().any(|w| w.contains("global admin")));
}

#[test]
fn basic_auth_is_refused_unless_declared() {
    let dir = tempfile::tempdir().unwrap();
    let mut basic = sync_ident(dir.path());
    basic.auth = RestAuth::Basic {
        username: "stadmin".into(),
    };
    let f = fx_with(replay(), cfg(), Some(basic.clone()));
    let e = block_on(f.host.list_repos(&f.id, None)).unwrap_err();
    assert!(matches!(&e, HostError::CredentialFailure { detail, .. } if detail.contains("10.0")));
    assert!(f.replay.log().is_empty(), "nothing sent");

    let mut t = replay();
    t.add(
        key("/rest/api/latest/repos?archived=ALL&start=0&limit=3"),
        status(401),
    );
    let g = fx_with(
        t,
        BbdcConfig {
            basic_auth_upgraded: true,
            ..cfg()
        },
        Some(basic),
    );
    let e = block_on(g.host.list_repos(&g.id, None)).unwrap_err();
    assert!(matches!(&e, HostError::CredentialFailure { detail, .. } if detail.contains("10.0")));
    let sent = g.replay.log().pop().unwrap();
    let auth = sent.header("Authorization").unwrap().expose().to_string();
    assert!(auth.starts_with("Basic "));
    assert!(!format!("{sent:?}").contains(&auth));
}

#[test]
fn git_credentials_follow_the_git_auth_setting() {
    let f = fx();
    let c = f.host.git_cred(&f.id.id).unwrap();
    let env = c.env("https://x/scm/acme/r.git");
    let v = env
        .iter()
        .find(|(k, _)| k == "GIT_CONFIG_VALUE_1")
        .map(|(_, v)| v.clone())
        .unwrap();
    // base64("stadmin:sync-token-value")
    assert_eq!(v, "Authorization: Basic c3RhZG1pbjpzeW5jLXRva2VuLXZhbHVl");
    assert!(!format!("{c:?}").contains("c3RhZG1p"));
    let c = f.host.git_cred(&f.users["bob"]).unwrap();
    let env = c.env("https://x/scm/acme/r.git");
    assert!(
        env.iter()
            .any(|(_, v)| v == "Authorization: Bearer user-token-bob")
    );
    assert_eq!(f.host.caps().kind, HostKind::Bbdc);
}

/// The stand's recorded exchange for `path` (sync identity).
fn stand_exchange(path: &str) -> serde_json::Value {
    let v: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/bbdc/stand.json")).unwrap();
    v["exchanges"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"] == path && e["sudo"].is_null())
        .unwrap_or_else(|| panic!("no exchange for {path}"))
        .clone()
}

/// TM-G18 (security-gaps §4.2): Bitbucket DC pages by `nextPageStart` and
/// never follows a host-supplied link. With a `Link` header and `next`
/// fields on another origin the listing stays on the configured origin;
/// a `nextPageStart` that is negative, non-numeric, huge, a path, or does
/// not advance ends in `Protocol`, with nothing sent elsewhere; hostile
/// page tokens likewise.
#[test]
fn paging_stays_on_the_origin() {
    // The first inventory page, as the stand recorded it.
    let first = {
        let f = fx();
        all_repos(&f.host, &f.id);
        f.replay.log()[0].path_and_query.clone()
    };
    let e = stand_exchange(&first);
    assert_eq!(e["body"]["isLastPage"], false, "the stand pages: {first}");
    let headers = |extra: bool| -> Vec<(String, String)> {
        let mut h: Vec<(String, String)> = e["headers"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string()))
            .collect();
        if extra {
            h.push((
                "Link".into(),
                "<https://evil.example.test/rest/api/latest/repos?start=3>; rel=\"next\"".into(),
            ));
        }
        h
    };
    let run = |body: serde_json::Value| {
        let mut t = replay();
        t.add(
            ReplayKey {
                method: Method::Get,
                path_and_query: first.clone(),
                sudo: None,
            },
            Response {
                status: 200,
                headers: headers(true),
                body: serde_json::to_vec(&body).unwrap(),
            },
        );
        let f = fx_with(t, cfg(), None);
        let mut out = Vec::new();
        let mut page = None;
        let res = loop {
            match block_on(f.host.list_repos(&f.id, page)) {
                Ok(p) => {
                    out.extend(p.items);
                    match p.next {
                        Some(n) => page = Some(n),
                        None => break Ok(out),
                    }
                }
                Err(e) => break Err(e),
            }
        };
        let sent: Vec<String> = f
            .replay
            .log()
            .into_iter()
            .map(|r| r.path_and_query)
            .collect();
        common::assert_on_origin(ORIGIN, &sent);
        assert!(!sent.iter().any(|p| p.contains("evil")), "{sent:?}");
        res
    };
    // Hostile links alone change nothing.
    let mut b = e["body"].clone();
    b["next"] = "https://evil.example.test/rest/api/latest/repos?start=3".into();
    b["links"] = serde_json::json!({"next": [{"href": "//evil.example.test/x"}]});
    let repos = run(b).expect("listing");
    assert!(repos.len() > 3);
    for m in &repos {
        assert!(
            m.clone_url.starts_with(&format!("{ORIGIN}/")),
            "{}",
            m.clone_url
        );
    }
    // Hostile `nextPageStart` values.
    let start = e["body"]["start"].as_u64().unwrap_or(0);
    for bad in [
        serde_json::json!(-1),
        serde_json::json!("x"),
        serde_json::json!(1e30),
        serde_json::json!("1/../../x"),
        serde_json::json!("https://evil.example.test/x"),
        serde_json::json!(start),
        serde_json::Value::Null,
    ] {
        let mut b = e["body"].clone();
        b["nextPageStart"] = bad.clone();
        let err = run(b).expect_err(&format!("{bad}"));
        assert_eq!(err.class(), ErrorClass::Protocol, "{bad}: {err}");
    }
    let f = fx();
    let sent = || -> Vec<String> {
        f.replay
            .log()
            .into_iter()
            .map(|r| r.path_and_query)
            .collect()
    };
    common::hostile_tokens_stay_home(&f.host, &f.id, ORIGIN, &sent);
}

/// R61 B2 (two states, at the adapter: the daemon does not build
/// Bitbucket Data Center hosts yet). State 1: repo 101 is listed at
/// `ACME/core-api` and the check confirms its clone URL. State 2, before
/// the next listing: 101 is renamed and a new repo 202 takes `core-api`.
/// The check, before or after a fetch, must refuse 101's stored URL: the
/// location answers with another id. A rename alone (the old location
/// answering 101 under another slug) refuses too, since the URL no longer
/// names it. Refusals name no repository or ref; another host's repo is
/// refused without a request.
#[test]
fn git_location_refuses_a_name_another_repo_now_holds() {
    let path = "/rest/api/latest/projects/ACME/repos/core-api";
    let f = listed(replay(), cfg());
    let metas: BTreeMap<RepoKey, lanternfish_scm::model::RepoMeta> = all_repos(&f.host, &f.id)
        .into_iter()
        .map(|m| (m.key.clone(), m))
        .collect();
    let core = metas[&rkey(101)].clone();
    assert_eq!(core.clone_url, format!("{ORIGIN}/scm/acme/core-api.git"));
    let confirm = |f: &Fx, url: &str| block_on(f.host.confirm_git_location(&f.id, &core, url));
    // State 1.
    confirm(&f, &core.clone_url).unwrap();
    // State 2: another repo at the old name.
    let mut t = replay();
    t.add(key(path), json(200, repo_json(202, "core-api")));
    let f = listed(t, cfg());
    let e = confirm(&f, &core.clone_url).unwrap_err();
    assert!(
        matches!(
            e,
            HostError::ResourceGone {
                confirmed: false,
                ..
            }
        ),
        "{e:?}"
    );
    // A rename the old location still answers for: the URL is stale.
    let mut t = replay();
    t.add(key(path), json(200, repo_json(101, "core-api-2")));
    let f = listed(t, cfg());
    let e = confirm(&f, &core.clone_url).unwrap_err();
    assert_eq!(e.class(), ErrorClass::Transient);
    let msg = format!("{e} {e:?}");
    for s in ["101", "core-api", "ACME", "acme", "refs/"] {
        assert!(!msg.contains(s), "{s} in {msg}");
    }
    // Gone.
    let mut t = replay();
    t.add(key(path), status(404));
    assert!(confirm(&listed(t, cfg()), &core.clone_url).is_err());
    // Another host's repo.
    let f = listed(replay(), cfg());
    let mut foreign = core.clone();
    foreign.key = RepoKey::new(HostId::new("other").unwrap(), repo(101));
    let n = f.replay.log().len();
    assert_eq!(
        class(block_on(f.host.confirm_git_location(
            &f.id,
            &foreign,
            &core.clone_url
        ))),
        ErrorClass::Protocol
    );
    assert_eq!(f.replay.log().len(), n);
}
