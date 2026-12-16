//! Unit tests for the GitHub adapter core (no network). The
//! recorded-response tests live in `tests/github_fixtures.rs`.

use std::sync::atomic::{AtomicI64, Ordering};

use super::*;
use crate::cost::{Tier, TierShares};
use crate::error::ErrorClass;
use crate::host::testing::now_or_never;
use crate::http::ReplayTransport;
use crate::model::Visibility;

const API: &str = "https://api.github.example.test";
const NOW: i64 = 1_800_000_000_000;

fn ident(dir: &std::path::Path, name: &str, cred: GhCred, role: GhRole) -> GitHubIdentity {
    let p = dir.join(name);
    std::fs::write(&p, format!("{name}-token\n")).unwrap();
    // A secret file must be 0600 (TM-G6).
    std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    GitHubIdentity {
        secret: SecretRef::File(p),
        cred,
        role,
        account_id: None,
    }
}

fn orgs() -> Vec<GhOrg> {
    vec![
        GhOrg {
            login: "acme".into(),
            id: 100,
        },
        GhOrg {
            login: "tools".into(),
            id: 200,
        },
    ]
}

fn cfg() -> GitHubConfig {
    GitHubConfig {
        orgs: orgs(),
        git_base: "https://github.example.test".into(),
        ..GitHubConfig::default()
    }
}

fn host_with(ids: Vec<(&str, GitHubIdentity)>, cfg: GitHubConfig) -> Result<GitHubHost, HostError> {
    GitHubHost::new(
        HostId::new("gh").unwrap(),
        Arc::new(ReplayTransport::new(API)),
        ids.into_iter()
            .map(|(k, v)| (IdentityId(k.into()), v))
            .collect(),
        cfg,
    )
}

/// A host with a clock the test moves.
fn clocked(h: GitHubHost) -> (GitHubHost, Arc<AtomicI64>) {
    let t = Arc::new(AtomicI64::new(NOW));
    let c = t.clone();
    (
        h.with_clock(Clock::fixed(move || c.load(Ordering::SeqCst))),
        t,
    )
}

fn app(dir: &std::path::Path) -> GitHubIdentity {
    ident(
        dir,
        "app",
        GhCred::App {
            app_id: "Iv23liEXAMPLE".into(),
        },
        GhRole::Sync,
    )
}

#[test]
fn config_refuses_unsafe_setups() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    let pat = || ident(p, "pat", GhCred::Pat, GhRole::Sync);
    // Credentials that cannot hold the role they were given.
    let refused = [
        ident(p, "u", GhCred::UserToken, GhRole::Sync),
        ident(p, "u", GhCred::UserToken, GhRole::User), // no account id
        ident(p, "a", GhCred::App { app_id: "".into() }, GhRole::Sync),
        ident(p, "a", GhCred::App { app_id: "x".into() }, GhRole::User),
        ident(p, "q", GhCred::Pat, GhRole::User),
    ];
    for i in refused {
        assert!(host_with(vec![("x", i.clone())], cfg()).is_err(), "{i:?}");
    }
    // Two sync identities; none.
    assert!(host_with(vec![("a", pat()), ("b", pat())], cfg()).is_err());
    assert!(
        host_with(
            vec![("h", ident(p, "h", GhCred::Pat, GhRole::Hooks))],
            cfg()
        )
        .is_err()
    );
    // A fine-grained PAT reads one organisation (F44).
    let fg = ident(p, "fg", GhCred::FineGrainedPat, GhRole::Sync);
    assert!(host_with(vec![("fg", fg.clone())], cfg()).is_err());
    let one = GitHubConfig {
        orgs: orgs()[..1].to_vec(),
        ..cfg()
    };
    assert!(host_with(vec![("fg", fg)], one).is_ok());
    for c in [
        GitHubConfig {
            orgs: vec![],
            ..cfg()
        },
        GitHubConfig {
            orgs: vec![
                GhOrg {
                    login: "acme".into(),
                    id: 1,
                },
                GhOrg {
                    login: "ACME".into(),
                    id: 2,
                },
            ],
            ..cfg()
        },
        GitHubConfig {
            orgs: vec![
                GhOrg {
                    login: "acme".into(),
                    id: 1,
                },
                GhOrg {
                    login: "beta".into(),
                    id: 1,
                },
            ],
            ..cfg()
        },
        GitHubConfig {
            orgs: vec![GhOrg {
                login: "acme".into(),
                id: 0,
            }],
            ..cfg()
        },
        GitHubConfig {
            orgs: vec![GhOrg {
                login: "../x".into(),
                id: 1,
            }],
            ..cfg()
        },
        GitHubConfig {
            per_page: 101,
            ..cfg()
        },
        GitHubConfig {
            per_page: 0,
            ..cfg()
        },
        GitHubConfig {
            rest_per_hour: 20_000.0,
            ..cfg()
        },
        GitHubConfig {
            rest_per_hour: 10.0,
            ..cfg()
        },
        GitHubConfig {
            git_base: "https://tok@github.example.test".into(),
            ..cfg()
        },
        GitHubConfig {
            git_base: "https://github.example.test/sub".into(),
            ..cfg()
        },
    ] {
        assert!(host_with(vec![("p", pat())], c.clone()).is_err(), "{c:?}");
    }
    assert!(host_with(vec![("p", pat())], cfg()).is_ok());
    assert!(host_with(vec![("app", app(p))], cfg()).is_ok());
}

/// Every op charges buckets that exist (§8); git ops never touch REST.
#[test]
fn costs_and_buckets() {
    let d = tempfile::tempdir().unwrap();
    let h = host_with(
        vec![("p", ident(d.path(), "p", GhCred::Pat, GhRole::Sync))],
        cfg(),
    )
    .unwrap();
    let names: BTreeSet<String> = h.default_buckets().iter().map(|b| b.id.0.clone()).collect();
    assert_eq!(
        names,
        ["git", "git-concurrency", "rest", "rest-minute", "user-rest"]
            .iter()
            .map(|s| s.to_string())
            .collect()
    );
    for op in [
        Op::ListRepos,
        Op::GetRepo,
        Op::ListPrs,
        Op::Advertise,
        Op::Fetch,
        Op::Subscribe,
        Op::SubscriptionHealth,
        Op::SyncPermsRepo,
        Op::SyncPermsUser,
        Op::ExpandGroup,
        Op::CheckRefAccess,
        Op::ValidateCredential,
    ] {
        for (b, _) in h.cost(&op).0 {
            assert!(names.contains(&b.0), "{op:?} charges missing bucket {b}");
        }
    }
    let ids = |op: Op| -> Vec<String> { h.cost(&op).0.into_iter().map(|(b, _)| b.0).collect() };
    assert_eq!(ids(Op::Fetch), ["git", "git-concurrency"]);
    assert_eq!(ids(Op::ListRepos), ["rest", "rest-minute"]);
    assert_eq!(h.cost(&Op::Subscribe).0[1].1, WRITE_POINTS);
    let rest = h
        .default_buckets()
        .into_iter()
        .find(|b| b.id.0 == "rest")
        .unwrap();
    assert_eq!(
        rest.kind,
        BucketKind::Window {
            limit: 4000.0,
            window: Duration::from_secs(3600)
        }
    );
    let mut bud = Budget::new(h.default_buckets(), TierShares::default(), 0.0).unwrap();
    for op in [Op::ListRepos, Op::Fetch, Op::Subscribe, Op::SyncPermsUser] {
        assert!(bud.try_charge(Tier::Meta, &h.cost(&op), 0.0).is_ok());
    }
}

fn resp(status: u16, headers: &[(&str, &str)]) -> Response {
    Response {
        status,
        headers: headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        body: vec![],
    }
}

/// §8: headers only lower; a limit below 60/h is ignored; resets and
/// `retry-after` are clamped; no guidance backs off 60 s doubling to
/// 15 min; a success resets the backoff; a 200 with `remaining: 0` blocks
/// the next call until the reset.
#[test]
fn rate_state_clamps_and_backoff() {
    let d = tempfile::tempdir().unwrap();
    let (h, t) = clocked(
        host_with(
            vec![("p", ident(d.path(), "p", GhCred::Pat, GhRole::Sync))],
            cfg(),
        )
        .unwrap(),
    );
    let s = &h.scope(&Auth::Own(IdentityId("p".into())));
    assert_eq!(s.key, "token:p");
    let secs = |n: i64| Duration::from_secs(n as u64);
    // Learned limits: 4000 is reported, 30 is ignored, NaN is ignored.
    h.note_rate(s, &resp(200, &[("x-ratelimit-limit", "4000")]), false);
    h.note_rate(s, &resp(200, &[("x-ratelimit-limit", "30")]), false);
    h.note_rate(s, &resp(200, &[("x-ratelimit-limit", "NaN")]), false);
    let sig = h.drain_limit_signals();
    assert_eq!(sig.iter().map(|s| s.limit).collect::<Vec<_>>(), [4000.0]);
    let mut bud = Budget::new(h.default_buckets(), TierShares::default(), 0.0).unwrap();
    let rest = BucketId(REST.into());
    apply_limit_signals(&mut bud, &sig);
    assert_eq!(bud.limit(&rest), Some(3200.0));
    apply_limit_signals(
        &mut bud,
        &[LimitSignal {
            bucket: rest.clone(),
            limit: 15_000.0,
        }],
    );
    assert_eq!(bud.limit(&rest), Some(3200.0), "never raised");

    // A reset three hours ahead is clamped to 65 minutes.
    let far = ((NOW / 1000) + 3 * 3600).to_string();
    let w = h.note_rate(
        s,
        &resp(
            403,
            &[("x-ratelimit-remaining", "0"), ("x-ratelimit-reset", &far)],
        ),
        true,
    );
    assert_eq!(w, Some(secs(65 * 60)));
    // While blocked, calls fail fast as Throttled.
    assert_eq!(
        h.check_blocked(s).unwrap_err().class(),
        ErrorClass::Throttled
    );
    let other = RateScope {
        key: "token:other".into(),
        ..s.clone()
    };
    assert!(h.check_blocked(&other).is_ok(), "per scope");
    t.store(NOW + 66 * 60_000, Ordering::SeqCst);
    assert!(h.check_blocked(s).is_ok());

    // `retry-after` of ten hours is capped at one.
    let w = h.note_rate(s, &resp(429, &[("retry-after", "36000")]), true);
    assert_eq!(w, Some(secs(3600)));
    // No guidance: 60 s, doubling to 15 min, reset by a success.
    let mut seen = Vec::new();
    for _ in 0..6 {
        seen.push(h.note_rate(s, &resp(403, &[]), true).unwrap().as_secs());
    }
    assert_eq!(seen, [60, 120, 240, 480, 900, 900]);
    h.note_rate(s, &resp(200, &[]), false);
    assert_eq!(h.note_rate(s, &resp(403, &[]), true), Some(secs(60)));

    // The last call of the window: the body is used, the next is blocked.
    let (h, t) = clocked(
        host_with(
            vec![("p", ident(d.path(), "p", GhCred::Pat, GhRole::Sync))],
            cfg(),
        )
        .unwrap(),
    );
    let reset = ((NOW / 1000) + 120).to_string();
    let w = h.note_rate(
        s,
        &resp(
            200,
            &[
                ("x-ratelimit-remaining", "0"),
                ("x-ratelimit-reset", &reset),
            ],
        ),
        false,
    );
    assert_eq!(w, None);
    assert!(h.check_blocked(s).is_err());
    t.store(NOW + 121_000, Ordering::SeqCst);
    assert!(h.check_blocked(s).is_ok());
    // A reset in the past never blocks.
    let past = ((NOW / 1000) - 600).to_string();
    h.note_rate(
        s,
        &resp(
            200,
            &[("x-ratelimit-remaining", "0"), ("x-ratelimit-reset", &past)],
        ),
        false,
    );
    assert!(h.check_blocked(s).is_ok());
}

/// Review fix (§8): a delegated user's own rate limit (403, remaining 0,
/// a 5,000/h limit header) is that user's: its throttle goes to
/// `user-rest:<identity>`, never to the loop's `rest` bucket, and its
/// limit header never lowers a configured 15,000/h. The sync identity's
/// scope is not fail-fasted by it. App-JWT calls are not `rest` either.
#[test]
fn user_and_jwt_rate_limits_never_touch_the_sync_bucket() {
    let d = tempfile::tempdir().unwrap();
    let mut t = ReplayTransport::new(API);
    t.label_auth("Bearer u-token", "user-u");
    let reset = ((NOW / 1000) + 3600).to_string();
    t.add(
        crate::http::ReplayKey {
            method: Method::Get,
            path_and_query: "/user".into(),
            sudo: Some("user-u".into()),
        },
        Response {
            status: 403,
            headers: vec![
                ("x-ratelimit-limit".into(), "5000".into()),
                ("x-ratelimit-remaining".into(), "0".into()),
                ("x-ratelimit-reset".into(), reset),
            ],
            body: br#"{"message":"API rate limit exceeded for user ID 11."}"#.to_vec(),
        },
    );
    let mut user = ident(d.path(), "u", GhCred::UserToken, GhRole::User);
    user.account_id = Some(11);
    let (h, _t) = clocked(
        GitHubHost::new(
            HostId::new("gh").unwrap(),
            Arc::new(t),
            BTreeMap::from([
                (
                    IdentityId("p".into()),
                    ident(d.path(), "p", GhCred::Pat, GhRole::Sync),
                ),
                (IdentityId("u".into()), user),
            ]),
            GitHubConfig {
                rest_per_hour: 15_000.0,
                ..cfg()
            },
        )
        .unwrap(),
    );
    let u = IdentityId("u".into());
    let call = || {
        now_or_never(h.call(
            Auth::Own(u.clone()),
            Request::get("/user"),
            RequestContext::SyncIdentity {
                identity: u.clone(),
            },
            PLAIN,
            &[],
        ))
    };
    let user_bucket = BucketId("user-rest:u".into());
    match call() {
        Err(HostError::Throttled { bucket, .. }) => assert_eq!(bucket, user_bucket),
        other => panic!("{other:?}"),
    }
    // While the user's scope is blocked: fail fast, still the user's.
    match call() {
        Err(HostError::Throttled { bucket, .. }) => assert_eq!(bucket, user_bucket),
        other => panic!("{other:?}"),
    }
    assert!(h.drain_limit_signals().is_empty(), "no learned rest limit");
    let throttles = h.drain_throttle();
    assert!(!throttles.is_empty());
    assert!(
        throttles.iter().all(|(b, _)| *b == user_bucket),
        "{throttles:?}"
    );
    // The loop's budget: the sync bucket keeps its limit and still charges.
    let mut bud = Budget::new(h.default_buckets(), TierShares::default(), 0.0).unwrap();
    for (b, w) in &throttles {
        bud.throttle(b, w.unwrap_or(BACKOFF_START), 0.0);
    }
    let rest = BucketId(REST.into());
    assert_eq!(bud.limit(&rest), Some(12_000.0));
    assert!(matches!(
        bud.try_charge(Tier::Meta, &h.cost(&Op::ListRepos), 1.0),
        Ok(Ok(()))
    ));
    assert!(
        h.check_blocked(&h.scope(&Auth::Own(h.sync.clone())))
            .is_ok()
    );
    assert!(
        h.check_blocked(&h.scope(&Auth::Org(h.sync.clone(), 0)))
            .is_ok()
    );
    // The sync identity's own answers still teach the rest limit.
    h.note_rate(
        &h.scope(&Auth::Org(h.sync.clone(), 0)),
        &resp(200, &[("x-ratelimit-limit", "5000")]),
        false,
    );
    assert_eq!(
        h.drain_limit_signals()
            .iter()
            .map(|s| (s.bucket.clone(), s.limit))
            .collect::<Vec<_>>(),
        [(rest.clone(), 5000.0)]
    );
    // App-JWT calls are not the loop's rest bucket either.
    let j = h.scope(&Auth::Jwt(IdentityId("app".into())));
    assert!(!j.sync && j.bucket.0.starts_with("app-jwt:"));
}

/// §4.3: the `next` link names this origin and `page + 1`; its path is not
/// compared (the by-id form is accepted), but on a server it must stay
/// under `/api/v3`.
#[test]
fn next_link_guard() {
    let d = tempfile::tempdir().unwrap();
    let h = host_with(
        vec![("p", ident(d.path(), "p", GhCred::Pat, GhRole::Sync))],
        cfg(),
    )
    .unwrap();
    let path = "/orgs/acme/repos";
    let ok = |n: &str| h.check_next(n, path, 1).is_ok();
    assert!(ok(&format!(
        "{API}/orgs/acme/repos?type=all&per_page=100&page=2"
    )));
    assert!(ok(&format!(
        "{API}/organizations/100/repos?page=2&per_page=100"
    )));
    for bad in [
        "https://evil.example.test/orgs/acme/repos?page=2".to_string(),
        "http://api.github.example.test/orgs/acme/repos?page=2".into(),
        "https://tok@api.github.example.test/orgs/acme/repos?page=2".into(),
        format!("{API}/orgs/acme/repos?page=3"),
        format!("{API}/orgs/acme/repos?page=1"),
        format!("{API}/orgs/acme/repos?per_page=100"),
        format!("{API}/orgs/acme/repos?page=2&page=2"),
        format!("{API}/orgs/acme/repos?page=two"),
        "/orgs/acme/repos?page=2".into(),
    ] {
        assert!(!ok(&bad), "{bad}");
    }
    let server = GitHubConfig {
        deployment: Deployment::Server,
        ..cfg()
    };
    let h = host_with(
        vec![("p", ident(d.path(), "p", GhCred::Pat, GhRole::Sync))],
        server,
    )
    .unwrap();
    let path = "/api/v3/orgs/acme/repos";
    assert!(
        h.check_next(&format!("{API}/api/v3/orgs/acme/repos?page=2"), path, 1)
            .is_ok()
    );
    assert!(
        h.check_next(
            &format!("{API}/api/v3/organizations/100/repos?page=2"),
            path,
            1
        )
        .is_ok()
    );
    assert!(
        h.check_next(&format!("{API}/orgs/acme/repos?page=2"), path, 1)
            .is_err()
    );
    assert!(
        h.check_next(&format!("{API}/api/v30/x?page=2"), path, 1)
            .is_err()
    );
}

fn meta(repo: &str, repo_id: &str) -> RepoMeta {
    RepoMeta {
        key: RepoKey::new(HostId::new("gh").unwrap(), HostRepoId::new(repo).unwrap()),
        repo_id: repo_id.into(),
        clone_url: format!(
            "https://github.example.test/{}.git",
            repo_id.trim_start_matches("gh/")
        ),
        default_branch: None,
        visibility: Visibility::Private,
        archived: false,
        disabled: false,
        fork_of: None,
        repository_access_private: false,
        guest_audience: Default::default(),
        etag: None,
        updated_at: None,
    }
}

#[test]
fn remember_seeds_locations_only_for_configured_orgs() {
    let d = tempfile::tempdir().unwrap();
    let h = host_with(
        vec![("p", ident(d.path(), "p", GhCred::Pat, GhRole::Sync))],
        cfg(),
    )
    .unwrap();
    assert!(h.remember(&meta("1001", "gh/acme/app")));
    assert!(h.remember(&meta("1002", "gh/tools/.github")));
    for (repo, rid) in [
        ("1003", "gh/other/app"),
        ("1004", "gh/acme/../x"),
        ("1005", "gh/acme"),
        ("01006", "gh/acme/app"),
        ("-7", "gh/acme/app"),
        ("abc", "gh/acme/app"),
        ("1008", "other/acme/app"),
    ] {
        assert!(!h.remember(&meta(repo, rid)), "{repo} {rid}");
    }
    assert_eq!(h.org_of(&HostRepoId::new("1001").unwrap()), Some(0));
    assert_eq!(h.org_of(&HostRepoId::new("1002").unwrap()), Some(1));
    // An unknown id is `Transient`, never "gone".
    assert_eq!(
        h.rec(&HostRepoId::new("999").unwrap()).unwrap_err().class(),
        ErrorClass::Transient
    );
    assert_eq!(
        h.rec(&HostRepoId::new("x").unwrap()).unwrap_err().class(),
        ErrorClass::Protocol
    );
}

/// §5.5, R11: the git credential is the organisation's cached installation
/// token as `x-access-token` Basic; one with less than 15 min left, or none,
/// is a credential failure (never a mint inside this synchronous call).
#[test]
fn git_credential_margins_app() {
    let d = tempfile::tempdir().unwrap();
    let (h, t) = clocked(host_with(vec![("app", app(d.path()))], cfg()).unwrap());
    let id = h.sync_identity();
    let acme = meta("1001", "gh/acme/app");
    let tools = meta("1002", "gh/tools/lib");
    let min = 60_000;
    let tok = |s: &str, left: i64| InstallToken {
        token: Secret::for_test(s),
        expires_at: UnixMillis(NOW + left * min),
        narrowed: true,
    };
    // Nothing cached: refused, and no network was touched.
    assert_eq!(
        h.git_cred_for(&acme, &id).unwrap_err().class(),
        ErrorClass::CredentialFailure
    );
    h.seed_token(0, tok("ghs_acme", 20));
    h.seed_token(1, tok("ghs_tools", 40));
    let basic = |m: &RepoMeta| {
        h.git_cred_for(m, &id)
            .unwrap()
            .unwrap()
            .authorization
            .unwrap()
            .expose()
            .to_string()
    };
    // Each repository gets its own organisation's token.
    assert_eq!(
        basic(&acme),
        format!("Basic {}", base64(b"x-access-token:ghs_acme"))
    );
    assert_eq!(
        basic(&tools),
        format!("Basic {}", base64(b"x-access-token:ghs_tools"))
    );
    // Six minutes later acme's token has 14 min left: refused; tools' is
    // still served.
    t.store(NOW + 6 * min, Ordering::SeqCst);
    let e = h.git_cred_for(&acme, &id).unwrap_err();
    assert_eq!(e.class(), ErrorClass::CredentialFailure);
    assert!(!format!("{e}").contains("ghs_acme"), "{e}");
    assert!(h.git_cred_for(&tools, &id).is_ok());
    // A repo of an unknown organisation, or another host, is never served.
    assert!(h.git_cred_for(&meta("1003", "gh/other/x"), &id).is_err());
    let mut foreign = acme.clone();
    foreign.key = RepoKey::new(HostId::new("other").unwrap(), acme.key.repo.clone());
    assert!(h.git_cred_for(&foreign, &id).is_err());
}

#[test]
fn git_credential_pat_needs_the_validated_login() {
    let d = tempfile::tempdir().unwrap();
    let h = host_with(
        vec![("p", ident(d.path(), "p", GhCred::Pat, GhRole::Sync))],
        cfg(),
    )
    .unwrap();
    let id = h.sync_identity();
    let m = meta("1001", "gh/acme/app");
    assert_eq!(
        h.git_cred_for(&m, &id).unwrap_err().class(),
        ErrorClass::CredentialFailure
    );
    *h.pat_login.lock().unwrap() = Some("sync-bot".into());
    let c = h.git_cred_for(&m, &id).unwrap().unwrap();
    assert_eq!(
        c.authorization.unwrap().expose(),
        format!("Basic {}", base64(b"sync-bot:p-token"))
    );
    // Another identity is never the git identity.
    let other = Identity {
        id: IdentityId("nobody".into()),
        host: h.id().clone(),
    };
    assert!(h.git_cred_for(&m, &other).is_err());
}

#[test]
fn git_remote_only_for_configured_org_urls() {
    let d = tempfile::tempdir().unwrap();
    let h = host_with(
        vec![("p", ident(d.path(), "p", GhCred::Pat, GhRole::Sync))],
        cfg(),
    )
    .unwrap();
    let id = h.sync_identity();
    let m = meta("1001", "gh/acme/app");
    assert_eq!(
        h.git_remote(&m, &id).unwrap().url,
        "https://github.example.test/acme/app.git"
    );
    for bad in [
        "https://evil.example.test/acme/app.git",
        "https://github.example.test/other/app.git",
        "https://github.example.test/acme/a/b.git",
        "https://github.example.test/acme/app",
    ] {
        let mut x = m.clone();
        x.clone_url = bad.into();
        assert!(h.git_remote(&x, &id).is_err(), "{bad}");
    }
}

/// What stays fail-closed after slice 2, and the slice-2 surfaces that
/// refuse bad input before any request: no group subject, no ref-level
/// ACL, a repo whose location is unknown, a non-canonical account, a hook
/// scope other than a configured organisation. A delivery without an
/// event header polls.
#[test]
fn surfaces_fail_closed_before_any_request() {
    let d = tempfile::tempdir().unwrap();
    let t = Arc::new(ReplayTransport::new(API));
    let h = GitHubHost::new(
        HostId::new("gh").unwrap(),
        t.clone(),
        BTreeMap::from([(
            IdentityId("p".into()),
            ident(d.path(), "p", GhCred::Pat, GhRole::Sync),
        )]),
        cfg(),
    )
    .unwrap();
    let id = h.sync_identity();
    let repo = HostRepoId::new("1001").unwrap();
    assert_eq!(
        now_or_never(h.sync_perms_repo(&id, &repo))
            .unwrap_err()
            .class(),
        ErrorClass::Transient,
        "location unknown until a listing"
    );
    let user = UserCredHandle {
        identity: IdentityId("p".into()),
        account: HostAccount {
            host: h.id().clone(),
            account: "05".into(),
        },
    };
    assert_eq!(
        now_or_never(h.sync_perms_user(&user)).unwrap_err().class(),
        ErrorClass::Protocol
    );
    let target = ReceiverTarget {
        url: "https://hooks.example.com/gh".into(),
        secret: None,
    };
    for scope in [
        SubScope::Group("acme".into()),
        SubScope::Group("unknown".into()),
        SubScope::Repo(repo.clone()),
        SubScope::System,
    ] {
        assert_eq!(
            now_or_never(h.subscribe(&id, &scope, &target))
                .unwrap_err()
                .class(),
            ErrorClass::Protocol,
            "{scope:?}"
        );
    }
    let sub = Subscription {
        id: "s".into(),
        host: h.id().clone(),
        host_sub_id: Some("07".into()),
        scope: SubScope::Group("acme".into()),
        target_url: None,
    };
    assert!(now_or_never(h.subscription_health(&id, &sub)).is_err());
    let g = HostGroup {
        host: h.id().clone(),
        group: "team".into(),
    };
    assert!(now_or_never(h.expand_group(&id, &g)).is_err());
    let acct = HostAccount {
        host: h.id().clone(),
        account: "5".into(),
    };
    assert!(now_or_never(h.check_ref_access(&id, &acct, &repo, "refs/heads/main")).is_err());
    let d = Delivery {
        subscription: "s".into(),
        headers: vec![],
        body_prefix: b"{}".to_vec(),
        truncated: false,
    };
    assert_eq!(
        h.parse_hint(&d),
        vec![Hint::Unparsed {
            subscription: "s".into()
        }]
    );
    assert!(t.misses().is_empty(), "no request was made");
}

/// OD6/R8: `anonymous_public` is a server statement; refused on cloud.
#[test]
fn anonymous_public_only_on_server() {
    let d = tempfile::tempdir().unwrap();
    let mk = |deployment| {
        host_with(
            vec![("p", ident(d.path(), "p", GhCred::Pat, GhRole::Sync))],
            GitHubConfig {
                deployment,
                anonymous_public: true,
                ..cfg()
            },
        )
    };
    assert!(mk(Deployment::Cloud).is_err());
    assert!(mk(Deployment::Server).is_ok());
}

/// F58: the documented test vector, through the receiver with this
/// adapter's verifier.
#[test]
fn documented_signature_vector() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("s");
    std::fs::write(&p, "It's a Secret to Everybody").unwrap();
    // A secret file must be 0600 (TM-G6).
    std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let sub = crate::receiver::SubEntry {
        id: "s".into(),
        host: HostId::new("gh").unwrap(),
        verifier: verifier(SecretRef::File(p).resolve().unwrap()),
    };
    let o = crate::receiver::receive(
        &HostId::new("gh").unwrap(),
        Some(&sub),
        &[(
            "x-hub-signature-256".into(),
            "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17".into(),
        )],
        &b"Hello, World!"[..],
        crate::receiver::Limits::default(),
    );
    assert!(o.delivery.is_ok());
}

#[test]
fn disabled_and_head() {
    let d = tempfile::tempdir().unwrap();
    let h = host_with(
        vec![("p", ident(d.path(), "p", GhCred::Pat, GhRole::Sync))],
        cfg(),
    )
    .unwrap();
    // Disabled repos are skipped; inventory owns the default branch.
    let mut m = meta("1001", "gh/acme/app");
    assert!(!h.skip_reconcile(&m) && !h.head_is_authoritative(&m));
    m.disabled = true;
    assert!(h.skip_reconcile(&m));
}

/// R118 (R116 review LOW): a non-JSON error body is untrusted bytes; no
/// error text quotes it. Only the status, or the JSON `message`, is kept.
const R118_MARKER: &str = "R118-MARKER-raw-body";

#[test]
fn error_text_never_quotes_a_non_json_body() {
    let bodies = [
        format!("<html><body>403 Forbidden {R118_MARKER}</body></html>"),
        R118_MARKER.to_string(),
        format!("{{\"message\": 7, \"x\": \"{R118_MARKER}\"}}"),
        format!("{{\"documentation_url\": \"{R118_MARKER}\"}}"),
        format!("{{\"message\": \"ok\", {R118_MARKER}"),
    ];
    for b in &bodies {
        let t = error_text(b.as_bytes());
        assert!(!t.contains(R118_MARKER), "{b:?} -> {t:?}");
    }
    // The JSON `message` is still kept (capped, control characters dropped).
    assert_eq!(
        error_text(br#"{"message":"Bad credentials"}"#),
        "Bad credentials"
    );
}

#[test]
fn a_non_json_403_or_401_body_reaches_no_error() {
    for status in [401u16, 403] {
        let d = tempfile::tempdir().unwrap();
        let mut t = ReplayTransport::new(API);
        t.add(
            crate::http::ReplayKey {
                method: Method::Get,
                path_and_query: "/user".into(),
                sudo: None,
            },
            Response {
                status,
                headers: vec![("content-type".into(), "text/html".into())],
                body: format!("<html><h1>{status}</h1><p>{R118_MARKER}</p></html>").into_bytes(),
            },
        );
        let (h, _c) = clocked(
            GitHubHost::new(
                HostId::new("gh").unwrap(),
                Arc::new(t),
                BTreeMap::from([(
                    IdentityId("p".into()),
                    ident(d.path(), "p", GhCred::Pat, GhRole::Sync),
                )]),
                cfg(),
            )
            .unwrap(),
        );
        let p = IdentityId("p".into());
        let e = now_or_never(h.call(
            Auth::Own(p.clone()),
            Request::get("/user"),
            RequestContext::SyncIdentity { identity: p },
            PLAIN,
            &[],
        ))
        .expect_err("a 401/403 is an error");
        let shown = format!("{e} {e:?}");
        assert!(!shown.contains(R118_MARKER), "{status}: {shown}");
    }
}
