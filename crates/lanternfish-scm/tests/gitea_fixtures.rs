//! Gitea adapter against recorded-response fixtures (no network).
//!
//! `fixtures/gitea/stand.json` is synthesized from the documented Gitea API
//! and `ops/stand/seed-gitea.sh` (lane/test-stand ba309d3); it is not a
//! capture. `fixtures/gitea/expected.tsv` is the stand's ground truth,
//! vendored from the same commit. The live test (`gitea_live.rs`) runs the
//! same assertion against the real stand.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;

use common::{all_repos, block_on, matrix_mismatches};
use lanternfish_scm::caps::HostKind;
use lanternfish_scm::cred::{CredKind, CredentialRecord, IdentityRole, SecretRef};
use lanternfish_scm::error::{ErrorClass, HostError};
use lanternfish_scm::host::{
    CodeHost, Delivery, Hint, Identity, ReceiverTarget, SubHealth, SubScope, UserCredHandle,
};
use lanternfish_scm::hosts::gitea::{GiteaConfig, GiteaHost, GiteaIdentity, team_group};
use lanternfish_scm::http::{Method, ReplayKey, ReplayTransport, Response};
use lanternfish_scm::model::{
    HostAccount, HostId, HostRepoId, IdentityId, RepoKey, Subject, Visibility,
};
use lanternfish_scm::readers::parse_expected;
use lanternfish_scm::receiver::{self, Limits, SubEntry, Verifier};

const ORIGIN: &str = "http://gitea.example.test:3000";

struct Fx {
    _dir: tempfile::TempDir,
    replay: Arc<ReplayTransport>,
    host: GiteaHost,
    id: Identity,
}

fn replay() -> ReplayTransport {
    let v: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/gitea/stand.json")).unwrap();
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
                body: serde_json::to_vec(&e["body"]).unwrap(),
            },
        );
    }
    t
}

fn get(path: &str) -> ReplayKey {
    ReplayKey {
        method: Method::Get,
        path_and_query: path.into(),
        sudo: None,
    }
}

fn status(code: u16, body: &str) -> Response {
    Response {
        status: code,
        headers: vec![],
        body: body.as_bytes().to_vec(),
    }
}

fn fx_with(t: ReplayTransport, scopes: &[&str], cfg: GiteaConfig) -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let tok = dir.path().join("token");
    std::fs::write(&tok, "fixture-token-value\n").unwrap();
    std::fs::set_permissions(&tok, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let replay = Arc::new(t);
    let ident = IdentityId("sync".into());
    let host_id = HostId::new("gitea").unwrap();
    let host = GiteaHost::new(
        host_id.clone(),
        HostKind::Gitea,
        replay.clone(),
        BTreeMap::from([(
            ident.clone(),
            GiteaIdentity {
                secret: SecretRef::File(tok),
                scopes: scopes.iter().map(|s| s.to_string()).collect(),
            },
        )]),
        cfg,
    )
    .unwrap();
    Fx {
        _dir: dir,
        replay,
        host,
        id: Identity {
            id: ident,
            host: host_id,
        },
    }
}

fn cfg() -> GiteaConfig {
    GiteaConfig {
        anonymous_public: true,
        page_limit: 3,
        max_pages: 20,
        ..GiteaConfig::default()
    }
}

fn fx() -> Fx {
    fx_with(replay(), &["all"], cfg())
}

fn repo(n: u32) -> HostRepoId {
    HostRepoId::new(n.to_string()).unwrap()
}

/// Requests carry the token and the sudo account in headers only.
fn assert_clean_requests(f: &Fx) {
    for r in f.replay.log() {
        let q = r.path_and_query.to_ascii_lowercase();
        assert!(
            !q.contains("token") && !q.contains("sudo") && !q.contains("fixture-token"),
            "{q}"
        );
        assert_eq!(
            r.header("Authorization").map(|h| h.expose()),
            Some("token fixture-token-value")
        );
        assert!(!format!("{r:?}").contains("fixture-token-value"));
    }
}

#[test]
fn stand_matrix_matches_expected_tsv() {
    let f = fx();
    let expected = parse_expected(include_str!("fixtures/gitea/expected.tsv")).unwrap();
    assert!(expected.iter().filter(|r| r.applies_to("gitea")).count() >= 10);
    let bad = matrix_mismatches(&f.host, &f.id, &expected);
    assert!(bad.is_empty(), "{bad:#?}");
    assert!(f.replay.misses().is_empty(), "{:?}", f.replay.misses());
    assert_clean_requests(&f);
    // Sudo requests carry the impersonated account in the header.
    assert!(
        f.replay
            .log()
            .iter()
            .any(|r| r.header("Sudo").map(|h| h.expose()) == Some("carol"))
    );
}

#[test]
fn inventory_pages_past_short_pages_and_ignores_body_clone_urls() {
    let f = fx();
    let repos = all_repos(&f.host, &f.id);
    // Server returns 2 per page for limit=3: a short page is not the end.
    assert_eq!(repos.len(), 8);
    let by = |n: &str| repos.iter().find(|m| m.repo_id == n).unwrap().clone();
    let core = by("gitea/acme/core-api");
    assert_eq!(core.key.repo.as_str(), "101");
    assert_eq!(core.clone_url, format!("{ORIGIN}/acme/core-api.git"));
    assert_eq!(core.default_branch.as_deref(), Some("refs/heads/main"));
    assert_eq!(core.visibility, Visibility::Private);
    assert_eq!(core.updated_at.map(|t| t.0), Some(1_795_987_751_000));
    assert_eq!(by("gitea/acme/handbook").visibility, Visibility::Limited);
    assert_eq!(by("gitea/acme/monorepo").visibility, Visibility::Limited);
    assert_eq!(by("gitea/acme-oss/oss-tool").visibility, Visibility::Public);
    for m in &repos {
        assert!(!m.clone_url.contains("evil"));
        assert_eq!(f.host.git_remote(m, &f.id).unwrap().url, m.clone_url);
    }
    let mut forged = core.clone();
    forged.clone_url = "https://evil.example.test/acme/core-api.git".into();
    assert!(f.host.git_remote(&forged, &f.id).is_err());
    forged.clone_url = format!("{ORIGIN}/acme/../x.git");
    assert!(f.host.git_remote(&forged, &f.id).is_err());
}

#[test]
fn team_without_code_unit_and_pull_false_grant_nothing() {
    let f = fx();
    let s = block_on(f.host.sync_perms_repo(&f.id, &repo(101))).unwrap();
    let subjects: Vec<_> = s.grants.iter().map(|g| g.subject.clone()).collect();
    assert!(subjects.contains(&Subject::Group(team_group(2))));
    assert!(
        subjects.contains(&Subject::Group(team_group(1))),
        "org Owners team added from the org list"
    );
    assert!(
        !subjects.contains(&Subject::Group(team_group(6))),
        "issues-only team has no code unit"
    );
    assert!(
        !subjects.contains(&Subject::Account("acme".into())),
        "org is not an account"
    );
    assert!(s.complete);
    let carol = UserCredHandle {
        identity: f.id.id.clone(),
        account: HostAccount {
            host: f.id.host.clone(),
            account: "carol".into(),
        },
    };
    let u = block_on(f.host.sync_perms_user(&carol)).unwrap();
    assert!(
        u.grants
            .iter()
            .all(|g| g.unit.repo().repo.as_str() != "105"),
        "legacy pull=false"
    );
}

#[test]
fn public_without_anonymous_config_is_signed_in_only() {
    let f = fx_with(
        replay(),
        &["all"],
        GiteaConfig {
            anonymous_public: false,
            ..cfg()
        },
    );
    let s = block_on(f.host.sync_perms_repo(&f.id, &repo(108))).unwrap();
    let subjects: Vec<_> = s.grants.iter().map(|g| g.subject.clone()).collect();
    assert!(subjects.contains(&Subject::NonRestricted));
    assert!(!subjects.contains(&Subject::Anonymous));
}

fn class(r: Result<impl std::fmt::Debug, HostError>) -> ErrorClass {
    r.unwrap_err().class()
}

#[test]
fn paging_failures_are_errors_never_shorter_lists() {
    // Page cap: admin users need 3 pages.
    let f = fx_with(
        replay(),
        &["all"],
        GiteaConfig {
            max_pages: 2,
            ..cfg()
        },
    );
    assert_eq!(
        class(block_on(f.host.sync_perms_repo(&f.id, &repo(104)))),
        ErrorClass::Protocol
    );

    // A 500 on page 2 of the collaborators.
    let mut t = replay();
    t.add(
        get("/api/v1/repos/acme/ops-secrets/collaborators?page=2&limit=3"),
        status(500, "boom"),
    );
    let f = fx_with(t, &["all"], cfg());
    assert_eq!(
        class(block_on(f.host.sync_perms_repo(&f.id, &repo(104)))),
        ErrorClass::Transient
    );

    // X-Total-Count disagrees with what paging returned.
    let mut t = replay();
    t.add(get("/api/v1/admin/users?page=1&limit=3"), {
        let v: serde_json::Value =
            serde_json::from_str(include_str!("fixtures/gitea/stand.json")).unwrap();
        let e = v["exchanges"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["path"] == "/api/v1/admin/users?page=1&limit=3")
            .unwrap()
            .clone();
        Response {
            status: 200,
            headers: vec![("x-total-count".into(), "9".into())],
            body: serde_json::to_vec(&e["body"]).unwrap(),
        }
    });
    let f = fx_with(t, &["all"], cfg());
    assert_eq!(
        class(block_on(f.host.sync_perms_repo(&f.id, &repo(101)))),
        ErrorClass::Transient
    );
}

#[test]
fn status_classification() {
    let mut t = replay();
    t.add(
        get("/api/v1/repos/search?sort=id&order=asc&page=1&limit=3"),
        status(401, "{}"),
    );
    t.add(get("/api/v1/repositories/999"), status(404, "{}"));
    t.add(get("/api/v1/repositories/998"), status(429, "{}"));
    let f = fx_with(t, &["all"], cfg());
    assert_eq!(
        class(block_on(f.host.list_repos(&f.id, None))),
        ErrorClass::CredentialFailure
    );
    assert_eq!(
        class(block_on(f.host.get_repo(&f.id, &repo(999)))),
        ErrorClass::ResourceGoneUnconfirmed
    );
    assert_eq!(
        class(block_on(f.host.get_repo(&f.id, &repo(998)))),
        ErrorClass::Throttled
    );
    // Non-numeric ids never reach the network.
    let n = f.replay.log().len();
    assert_eq!(
        class(block_on(
            f.host.get_repo(&f.id, &HostRepoId::new("a/b").unwrap())
        )),
        ErrorClass::Protocol
    );
    assert_eq!(f.replay.log().len(), n);
    // An unknown identity is a credential failure, not a request.
    let other = Identity {
        id: IdentityId("nobody".into()),
        host: f.id.host.clone(),
    };
    assert_eq!(
        class(block_on(f.host.list_repos(&other, None))),
        ErrorClass::CredentialFailure
    );
}

/// A narrow token gets "non-member" answers on org-role calls [GT20]: that
/// must be a credential failure, never a revocation of the team's members.
#[test]
fn narrow_token_non_member_answers_are_credential_failures() {
    let mut t = replay();
    t.add(
        get("/api/v1/orgs/acme/teams?page=1&limit=3"),
        status(404, r#"{"message":"not found"}"#),
    );
    let f = fx_with(
        t,
        &["read:repository", "read:organization", "read:admin"],
        cfg(),
    );
    assert_eq!(
        class(block_on(f.host.sync_perms_repo(&f.id, &repo(101)))),
        ErrorClass::CredentialFailure
    );

    // A narrow token cannot tell "user-owned" from "org hidden from me".
    let mut t = replay();
    t.add(get("/api/v1/orgs/acme"), status(404, "{}"));
    let f = fx_with(t, &["read:repository"], cfg());
    assert_eq!(
        class(block_on(f.host.sync_perms_repo(&f.id, &repo(101)))),
        ErrorClass::CredentialFailure
    );

    // Sudo needs full scope: refused before any request.
    let f = fx_with(replay(), &["read:repository"], cfg());
    let h = UserCredHandle {
        identity: f.id.id.clone(),
        account: HostAccount {
            host: f.id.host.clone(),
            account: "alice".into(),
        },
    };
    assert_eq!(
        class(block_on(f.host.sync_perms_user(&h))),
        ErrorClass::CredentialFailure
    );
    assert!(f.replay.log().is_empty());
}

#[test]
fn untrusted_bodies_are_protocol_errors() {
    let mut t = replay();
    t.add(
        get("/api/v1/repos/acme/ops-secrets/collaborators?page=1&limit=3"),
        status(200, r#"[{"id":5,"login":"dave/../../admin"}]"#),
    );
    t.add(get("/api/v1/repositories/106"), status(200, "{not json"));
    t.add(
        get("/api/v1/repositories/107"),
        status(200, r#"{"id":107,"name":"x","full_name":"acme/monorepo","owner":{"id":10,"login":"acme"},"private":false}"#),
    );
    let f = fx_with(t, &["all"], cfg());
    for r in [104, 106, 107] {
        assert_eq!(
            class(block_on(f.host.sync_perms_repo(&f.id, &repo(r)))),
            ErrorClass::Protocol,
            "{r}"
        );
    }
}

#[test]
fn prs_and_rest_refs() {
    let f = fx();
    let p = block_on(f.host.list_prs(&f.id, &repo(107), None)).unwrap();
    assert_eq!(p.items.len(), 2);
    assert!(p.items[0].same_repo && p.items[0].source_ref == "refs/heads/dev");
    assert!(!p.items[1].same_repo, "fork PR");
    let refs = block_on(f.host.list_refs_rest(&f.id, &repo(107))).unwrap();
    let names: Vec<_> = refs.iter().map(|(r, _)| r.as_str()).collect();
    assert!(names.contains(&"refs/heads/release/1.0") && names.contains(&"refs/tags/v1.0"));
}

#[test]
fn subscribe_and_health() {
    let dir = tempfile::tempdir().unwrap();
    let sec = dir.path().join("hook");
    std::fs::write(&sec, "hook-secret").unwrap();
    std::fs::set_permissions(&sec, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let url = "https://lf.example.test/hooks/gitea/tok";
    let target = ReceiverTarget {
        url: url.into(),
        secret: Some(SecretRef::File(sec)),
    };
    let f = fx();
    let scope = SubScope::Repo(repo(107));
    let empty = dir.path().join("empty");
    std::fs::write(&empty, "\n").unwrap();
    std::fs::set_permissions(&empty, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let blank = ReceiverTarget {
        url: url.into(),
        secret: Some(SecretRef::File(empty)),
    };
    assert!(
        block_on(f.host.subscribe(&f.id, &scope, &blank)).is_err(),
        "an empty secret is never registered"
    );
    let sub = block_on(f.host.subscribe(&f.id, &scope, &target)).unwrap();
    assert_eq!(sub.host_sub_id.as_deref(), Some("42"));
    let post = f
        .replay
        .log()
        .into_iter()
        .find(|r| r.method == Method::Post)
        .unwrap();
    assert_eq!(post.path_and_query, "/api/v1/repos/acme/monorepo/hooks");
    let body: serde_json::Value = serde_json::from_slice(post.body.as_ref().unwrap()).unwrap();
    assert_eq!(body["config"]["secret"], "hook-secret");
    assert_eq!(body["config"]["url"], url);
    assert_eq!(body["type"], "gitea");
    assert!(
        body["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e == "push")
    );
    assert!(!format!("{post:?}").contains("fixture-token-value"));
    assert_eq!(
        block_on(f.host.subscription_health(&f.id, &sub)).unwrap(),
        SubHealth::Healthy
    );

    let mut moved = sub.clone();
    moved.target_url = Some("https://other.example.test/h".into());
    assert!(matches!(
        block_on(f.host.subscription_health(&f.id, &moved)).unwrap(),
        SubHealth::Degraded(_)
    ));

    let mut t = replay();
    t.add(
        get("/api/v1/repos/acme/monorepo/hooks/42"),
        status(
            200,
            r#"{"id":42,"active":false,"config":{},"events":["push"]}"#,
        ),
    );
    let f2 = fx_with(t, &["all"], cfg());
    assert_eq!(
        block_on(f2.host.subscription_health(&f2.id, &sub)).unwrap(),
        SubHealth::Disabled { by_host: false }
    );
    let mut t = replay();
    t.add(
        get("/api/v1/repos/acme/monorepo/hooks/42"),
        status(404, "{}"),
    );
    let f3 = fx_with(t, &["all"], cfg());
    assert_eq!(
        block_on(f3.host.subscription_health(&f3.id, &sub)).unwrap(),
        SubHealth::Missing
    );

    // No secret, no hook.
    let bare = ReceiverTarget {
        url: url.into(),
        secret: None,
    };
    assert!(block_on(f.host.subscribe(&f.id, &scope, &bare)).is_err());
}

#[test]
fn signed_push_delivery_becomes_a_refs_hint() {
    let f = fx();
    let secret = "hook-secret";
    let sub = SubEntry {
        id: "gitea:hook:42".into(),
        host: f.id.host.clone(),
        verifier: Verifier::HmacSha256 {
            header: "X-Gitea-Signature".into(),
            secret: {
                let d = tempfile::tempdir().unwrap();
                let p = d.path().join("s");
                std::fs::write(&p, secret).unwrap();
                std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600))
                    .unwrap();
                SecretRef::File(p).resolve().unwrap()
            },
        },
    };
    let body = br#"{"ref":"refs/heads/main","before":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","after":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","commits":[],"total_commits":0,"repository":{"id":107,"full_name":"acme/monorepo"}}"#;
    let headers = |event: &str, sig: String| {
        vec![
            ("X-Gitea-Event".to_string(), event.to_string()),
            ("X-Gitea-Delivery".to_string(), "d-1".to_string()),
            ("X-Gitea-Signature".to_string(), sig),
        ]
    };
    let sig = receiver::sign_hex(secret.as_bytes(), body);
    let o = receiver::receive(
        &f.id.host,
        Some(&sub),
        &headers("push", sig.clone()),
        &body[..],
        Limits::default(),
    );
    assert_eq!(o.status, 204);
    let d = o.delivery.unwrap();
    assert_eq!(f.host.parse_hint(&d), vec![Hint::Refs { repo: repo(107) }]);

    let mut tampered = body.to_vec();
    let at = tampered.len() - 5;
    tampered[at] = b'9';
    let o = receiver::receive(
        &f.id.host,
        Some(&sub),
        &headers("push", sig),
        &tampered[..],
        Limits::default(),
    );
    assert_eq!((o.status, o.delivery.is_err()), (204, true));

    let hint = |event: Option<&str>, body: &[u8], truncated: bool| {
        f.host.parse_hint(&Delivery {
            subscription: "s".into(),
            headers: event
                .map(|e| vec![("x-gitea-event".into(), e.into())])
                .unwrap_or_default(),
            body_prefix: body.to_vec(),
            truncated,
        })
    };
    let repo_body = br#"{"action":"created","repository":{"id":108}}"#;
    assert_eq!(
        hint(Some("repository"), repo_body, false),
        vec![Hint::RepoLifecycle { repo: repo(108) }]
    );
    assert_eq!(
        hint(Some("delete"), repo_body, false),
        vec![Hint::Refs { repo: repo(108) }]
    );
    assert!(hint(Some("issues"), repo_body, false).is_empty());
    let unparsed = vec![Hint::Unparsed {
        subscription: "s".into(),
    }];
    assert_eq!(hint(Some("push"), b"{junk", false), unparsed);
    assert_eq!(
        hint(Some("push"), br#"{"repository":{"id":-1}}"#, false),
        unparsed
    );
    assert_eq!(hint(None, repo_body, false), unparsed);
    assert_eq!(hint(Some("push"), repo_body, true), unparsed);
}

#[test]
fn credential_validation() {
    let f = fx();
    let rec = |kind, scopes: &[&str]| CredentialRecord {
        id: f.id.id.clone(),
        host: f.id.host.clone(),
        role: IdentityRole::Sync,
        principal: None,
        kind,
        secret: SecretRef::File(f._dir.path().join("token")),
        scopes: scopes.iter().map(|s| s.to_string()).collect(),
        expires_at: None,
    };
    let full = block_on(f.host.validate_credential(&rec(CredKind::Pat, &["all"]))).unwrap();
    assert!(full.accepted && full.warnings.is_empty() && full.scope_full == Some(true));
    let narrow = block_on(
        f.host
            .validate_credential(&rec(CredKind::Pat, &["read:repository"])),
    )
    .unwrap();
    assert!(narrow.accepted && !narrow.warnings.is_empty());
    let n = f.replay.log().len();
    let bad = block_on(
        f.host
            .validate_credential(&rec(CredKind::AppPassword, &["all"])),
    )
    .unwrap();
    assert!(!bad.accepted);
    assert_eq!(f.replay.log().len(), n, "rejected kinds are not sent");
}

/// Negative controls: the matrix assertion must catch both a dropped grant
/// (false negative) and an extra one (leak).
#[test]
fn matrix_assertion_catches_drops_and_leaks() {
    let expected = parse_expected(include_str!("fixtures/gitea/expected.tsv")).unwrap();
    let mut t = replay();
    t.add(
        get("/api/v1/repos/acme/ops-secrets/collaborators?page=1&limit=3"),
        status(200, "[]"),
    );
    let f = fx_with(t, &["all"], cfg());
    let bad = matrix_mismatches(&f.host, &f.id, &expected);
    assert!(bad.iter().any(|b| b.starts_with("ops-secrets")), "{bad:?}");

    let mut t = replay();
    t.add(
        get("/api/v1/repos/acme/core-api/collaborators?page=1&limit=3"),
        status(200, r#"[{"id":6,"login":"erin"}]"#),
    );
    t.add(
        get("/api/v1/repos/acme/core-api/collaborators?page=2&limit=3"),
        status(200, "[]"),
    );
    let f = fx_with(t, &["all"], cfg());
    let bad = matrix_mismatches(&f.host, &f.id, &expected);
    assert!(bad.iter().any(|b| b.starts_with("core-api")), "{bad:?}");
}

#[test]
fn user_owned_repo_grants_owner_and_skips_teams() {
    let f = fx();
    let s = block_on(f.host.sync_perms_repo(&f.id, &repo(201))).unwrap();
    let subjects: Vec<_> = s.grants.iter().map(|g| g.subject.clone()).collect();
    assert_eq!(
        subjects,
        vec![
            Subject::Account("alice".into()),
            Subject::Account("bob".into()),
            Subject::Account("stadmin".into()),
        ]
    );
    assert!(s.complete);
    assert!(
        f.replay
            .log()
            .iter()
            .all(|r| !r.path_and_query.contains("/teams"))
    );
    assert!(f.replay.misses().is_empty(), "{:?}", f.replay.misses());
}

/// Review L-a (perm-freshness): a repo snapshot that names the site admins
/// from the cached `/admin/users` listing is dated no later than that
/// listing, so the cached admins are never honoured past `max_staleness`
/// after they were read.
#[test]
fn a_repo_snapshot_is_dated_by_the_cached_admin_listing() {
    let f = fx();
    let before = lanternfish_scm::model::UnixMillis::now();
    block_on(f.host.site_accounts(&f.id.id)).unwrap();
    let filled = lanternfish_scm::model::UnixMillis::now();
    std::thread::sleep(std::time::Duration::from_millis(30));
    let s = block_on(f.host.sync_perms_repo(&f.id, &repo(101))).unwrap();
    assert!(
        s.as_of >= before && s.as_of <= filled,
        "as_of {:?} is after the admin listing ({:?}..{:?})",
        s.as_of,
        before,
        filled
    );
}

#[test]
fn restricted_accounts_are_surfaced() {
    let mut t = replay();
    t.add(
        get("/api/v1/admin/users?page=1&limit=3"),
        Response {
            status: 200,
            headers: vec![("x-total-count".into(), "2".into())],
            body: br#"[{"id":1,"login":"stadmin","is_admin":true},{"id":6,"login":"erin","restricted":true}]"#.to_vec(),
        },
    );
    t.add(get("/api/v1/admin/users?page=2&limit=3"), status(200, "[]"));
    let f = fx_with(t, &["all"], cfg());
    let acc = block_on(f.host.site_accounts(&f.id.id)).unwrap();
    assert!(acc.restricted.contains("erin") && !acc.restricted.contains("stadmin"));
    assert!(acc.admins.contains("stadmin") && acc.all.len() == 2);
}

/// A declared `all` scope that the probes contradict fails registration
/// (design §12.1): otherwise a 404 on `/orgs/{owner}` would be read as
/// "user-owned" and the org's teams silently dropped.
#[test]
fn declared_full_scope_is_probed() {
    let mut t = replay();
    t.add(get("/api/v1/admin/users?page=1&limit=1"), status(403, "{}"));
    let f = fx_with(t, &["all"], cfg());
    let rec = CredentialRecord {
        id: f.id.id.clone(),
        host: f.id.host.clone(),
        role: IdentityRole::Sync,
        principal: None,
        kind: CredKind::Pat,
        secret: SecretRef::File(f._dir.path().join("token")),
        scopes: vec!["all".into()],
        expires_at: None,
    };
    let r = block_on(f.host.validate_credential(&rec)).unwrap();
    assert!(!r.accepted && r.scope_full == Some(false), "{r:?}");

    let mut t = replay();
    t.add(
        ReplayKey {
            method: Method::Get,
            path_and_query: "/api/v1/user".into(),
            sudo: Some("stadmin".into()),
        },
        status(200, r#"{"id":2,"login":"alice"}"#),
    );
    let f = fx_with(t, &["all"], cfg());
    let r = block_on(f.host.validate_credential(&CredentialRecord {
        secret: SecretRef::File(f._dir.path().join("token")),
        ..rec
    }))
    .unwrap();
    assert!(!r.accepted, "sudo that answers as someone else is not sudo");
}

/// A REST 429 with `Retry-After` is recorded for the budget holder (the
/// sync loop drains it into `Budget::throttle`), not dropped.
#[test]
fn throttle_signals_reach_the_budget_holder() {
    let mut t = replay();
    t.add(get("/api/v1/repositories/999"), {
        let mut r = status(429, "{}");
        r.headers.push(("retry-after".into(), "300".into()));
        r
    });
    let f = fx_with(t, &["all"], cfg());
    assert!(f.host.drain_throttle().is_empty());
    let e = block_on(f.host.get_repo(&f.id, &HostRepoId::new("999").unwrap())).unwrap_err();
    assert_eq!(e.class(), ErrorClass::Throttled);
    let sig = f.host.drain_throttle();
    assert_eq!(sig.len(), 1, "{sig:?}");
    assert_eq!(sig[0].1, Some(std::time::Duration::from_secs(300)));
    assert!(f.host.drain_throttle().is_empty(), "drained once");
}

/// The stand's recorded exchange for `path` (sync identity).
fn stand_exchange(path: &str) -> serde_json::Value {
    let v: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/gitea/stand.json")).unwrap();
    v["exchanges"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"] == path && e["sudo"].is_null())
        .unwrap_or_else(|| panic!("no exchange for {path}"))
        .clone()
}

/// TM-G18 (security-gaps §4.2): Gitea pages by number and never follows a
/// host-supplied link. A listing whose page carries a `Link: rel="next"`
/// header, `next`/`links` fields and clone URLs on another origin sends
/// every request to the configured origin and emits clone URLs built from
/// it; hostile page tokens end in `Protocol` with nothing sent elsewhere.
#[test]
fn paging_stays_on_the_origin() {
    let path = "/api/v1/repos/search?sort=id&order=asc&page=1&limit=3";
    let e = stand_exchange(path);
    let mut body = e["body"].clone();
    body["next"] = "https://evil.example.test/api/v1/repos/search?page=2".into();
    body["links"] = serde_json::json!({"next": "//evil.example.test/api/v1/repos/search?page=2"});
    let mut headers: Vec<(String, String)> = e["headers"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string()))
        .collect();
    headers.push((
        "Link".into(),
        "<https://evil.example.test/api/v1/repos/search?page=2>; rel=\"next\"".into(),
    ));
    let mut t = replay();
    t.add(
        get(path),
        Response {
            status: 200,
            headers,
            body: serde_json::to_vec(&body).unwrap(),
        },
    );
    let f = fx_with(t, &["all"], cfg());
    let repos = all_repos(&f.host, &f.id);
    assert!(repos.len() > 3, "paged past page 1: {}", repos.len());
    for m in &repos {
        assert!(
            m.clone_url.starts_with(&format!("{ORIGIN}/")),
            "{}",
            m.clone_url
        );
    }
    let sent = || -> Vec<String> {
        f.replay
            .log()
            .into_iter()
            .map(|r| r.path_and_query)
            .collect()
    };
    common::assert_on_origin(ORIGIN, &sent());
    assert!(!sent().iter().any(|p| p.contains("evil")), "{:?}", sent());
    assert!(f.replay.misses().is_empty(), "{:?}", f.replay.misses());
    common::hostile_tokens_stay_home(&f.host, &f.id, ORIGIN, &sent);
}

/// The stand's body for `path`.
fn stand_body(path: &str) -> serde_json::Value {
    let v: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/gitea/stand.json")).unwrap();
    v["exchanges"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"] == path)
        .map(|e| e["body"].clone())
        .unwrap()
}

/// R61 B2: before and after every git exchange, the repo read by its id
/// still has the `owner/name` the clone URL is built from. A rename
/// (another repo may now hold the old name), a stale stored URL, a repo
/// gone, or another host's repo refuses; the refusal names no repository
/// or ref.
#[test]
fn git_location_reads_the_id_and_compares_owner_and_name() {
    let path = "/api/v1/repositories/101";
    let f = fx();
    let core = all_repos(&f.host, &f.id)
        .into_iter()
        .find(|m| m.key.repo == repo(101))
        .unwrap();
    assert_eq!(core.clone_url, format!("{ORIGIN}/acme/core-api.git"));
    let confirm = |f: &Fx, url: &str| block_on(f.host.confirm_git_location(&f.id, &core, url));
    confirm(&f, &core.clone_url).unwrap();
    let stale = format!("{ORIGIN}/acme/core-api-old.git");
    assert_eq!(class(confirm(&f, &stale)), ErrorClass::Transient);
    // Renamed (and possibly another repo at the old name).
    let mut t = replay();
    let mut b = stand_body(path);
    b["name"] = "core-api-2".into();
    b["full_name"] = "acme/core-api-2".into();
    t.add(get(path), status(200, &b.to_string()));
    let f = fx_with(t, &["all"], cfg());
    let e = confirm(&f, &core.clone_url).unwrap_err();
    assert_eq!(e.class(), ErrorClass::Transient);
    let msg = format!("{e} {e:?}");
    for s in ["101", "core-api", "acme", "refs/"] {
        assert!(!msg.contains(s), "{s} in {msg}");
    }
    // Transferred to another owner.
    let mut t = replay();
    let mut b = stand_body(path);
    b["full_name"] = "acme-oss/core-api".into();
    b["owner"]["login"] = "acme-oss".into();
    t.add(get(path), status(200, &b.to_string()));
    assert!(confirm(&fx_with(t, &["all"], cfg()), &core.clone_url).is_err());
    // Gone.
    let mut t = replay();
    t.add(get(path), status(404, "{}"));
    assert!(confirm(&fx_with(t, &["all"], cfg()), &core.clone_url).is_err());
    // Another host's repo: refused without a request.
    let f = fx();
    let mut foreign = core.clone();
    foreign.key = RepoKey::new(HostId::new("other").unwrap(), repo(101));
    assert_eq!(
        class(block_on(f.host.confirm_git_location(
            &f.id,
            &foreign,
            &core.clone_url
        ))),
        ErrorClass::Protocol
    );
    assert!(f.replay.log().is_empty());
}

// ---- R124 slice 2: account lookups (team-eval.md §1.3) ---------------------

use lanternfish_scm::lookup::{AccountAnswer, AccountKind, AccountQuery};

fn gitea_user(id: i64, login: &str, full: &str) -> serde_json::Value {
    serde_json::json!({"id": id, "login": login, "full_name": full, "email": format!("{login}@example.test")})
}

fn json_resp(code: u16, v: serde_json::Value) -> Response {
    Response {
        status: code,
        headers: vec![],
        body: serde_json::to_vec(&v).unwrap(),
    }
}

#[test]
fn gitea_lookup_by_id_and_by_login() {
    let mut t = replay();
    t.add(
        get("/api/v1/users/search?uid=2"),
        json_resp(
            200,
            serde_json::json!({"ok": true, "data": [gitea_user(2, "alice", "Alice A")]}),
        ),
    );
    t.add(
        get("/api/v1/users/search?uid=99"),
        json_resp(200, serde_json::json!({"ok": true, "data": []})),
    );
    t.add(
        get("/api/v1/users/Alice"),
        json_resp(200, gitea_user(2, "alice", "Alice A")),
    );
    t.add(get("/api/v1/users/nobody"), status(404, "{}"));
    t.add(
        get("/api/v1/users/search?uid=3"),
        json_resp(
            200,
            serde_json::json!({"ok": true, "data": [gitea_user(4, "dave", "")]}),
        ),
    );
    let f = fx_with(t, &["all"], cfg());
    let q = |q| block_on(f.host.lookup_account(&f.id.id, &q));
    let want = AccountAnswer {
        id: "2".into(),
        login: Some("alice".into()),
        display: Some("Alice A".into()),
        kind: AccountKind::User,
    };
    assert_eq!(q(AccountQuery::Id("2".into())).unwrap(), Some(want.clone()));
    // A login answer carries no type (Gitea's user answers have none); the
    // by-uid search lists individual accounts only.
    assert_eq!(
        q(AccountQuery::Login("Alice".into())).unwrap(),
        Some(AccountAnswer {
            kind: AccountKind::Unknown,
            ..want
        })
    );
    assert_eq!(q(AccountQuery::Id("99".into())).unwrap(), None);
    assert_eq!(q(AccountQuery::Login("nobody".into())).unwrap(), None);
    // The search answered another uid: refused.
    assert_eq!(
        q(AccountQuery::Id("3".into())).unwrap_err().class(),
        ErrorClass::Protocol
    );
    let n = f.replay.log().len();
    assert!(q(AccountQuery::Login("a/b".into())).is_err());
    assert_eq!(f.replay.log().len(), n, "no request for a bad login");
    assert!(f.replay.misses().is_empty(), "{:?}", f.replay.misses());
}

/// Slice-2 review L2: a 403 on a login lookup is the host refusing the
/// sync identity, never "no such account"; a 404 stays "no such
/// account".
#[test]
fn gitea_login_lookup_403_is_a_refusal_not_no_account() {
    let mut t = replay();
    t.add(get("/api/v1/users/jdoe"), status(403, "{}"));
    t.add(get("/api/v1/users/nobody"), status(404, "{}"));
    let f = fx_with(t, &["all"], cfg());
    let q = |q| block_on(f.host.lookup_account(&f.id.id, &q));
    let e = q(AccountQuery::Login("jdoe".into())).expect_err("a 403 is not an answer");
    assert_eq!(e.class(), ErrorClass::CredentialFailure, "{e}");
    assert_eq!(q(AccountQuery::Login("nobody".into())).unwrap(), None);
    assert!(f.replay.misses().is_empty(), "{:?}", f.replay.misses());
}
