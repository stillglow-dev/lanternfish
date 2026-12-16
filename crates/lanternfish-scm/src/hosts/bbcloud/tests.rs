//! Unit tests for the Bitbucket Cloud adapter core (no network). The
//! recorded-response tests live in `tests/bbcloud_fixtures.rs`.

use super::*;
use crate::cost::{Tier, TierShares};
use crate::http::ReplayTransport;

const API: &str = "https://api.bitbucket.org";

fn ident(dir: &std::path::Path, name: &str, cred: BbcCred, roles: &[BbcRole]) -> BbcIdentity {
    let p = dir.join(name);
    std::fs::write(&p, format!("{name}-token\n")).unwrap();
    std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    BbcIdentity {
        secret: SecretRef::File(p),
        cred,
        roles: roles.iter().copied().collect(),
        account_uuid: None,
    }
}

fn cfg() -> BbcConfig {
    BbcConfig {
        workspaces: vec!["acme".into()],
        ..BbcConfig::default()
    }
}

fn host_with(ids: Vec<(&str, BbcIdentity)>, cfg: BbcConfig) -> Result<BbcHost, HostError> {
    BbcHost::new(
        HostId::new("bbc").unwrap(),
        Arc::new(ReplayTransport::new(API)),
        ids.into_iter()
            .map(|(k, v)| (IdentityId(k.into()), v))
            .collect(),
        cfg,
    )
}

fn iid(s: &str) -> IdentityId {
    IdentityId(s.into())
}

#[test]
fn config_refuses_unsafe_credentials_and_roles() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    let refused = [
        // Implicit grant: no refresh token, silently stops after 2 h.
        ident(
            p,
            "u",
            BbcCred::OAuth(OAuthGrant::Implicit),
            &[BbcRole::User],
        ),
        // Client credentials: whose identity is undocumented.
        ident(
            p,
            "c",
            BbcCred::OAuth(OAuthGrant::ClientCredentials),
            &[BbcRole::Inventory],
        ),
        // Access tokens are not accepted by the permission endpoints.
        ident(p, "a", BbcCred::AccessToken, &[BbcRole::Perms]),
        // Hooks need an owner's API token.
        ident(p, "h", BbcCred::AccessToken, &[BbcRole::Hooks]),
        // A delegated token never holds a sync role.
        ident(
            p,
            "m",
            BbcCred::OAuth(OAuthGrant::AuthorizationCode),
            &[BbcRole::User, BbcRole::Inventory],
        ),
    ];
    for i in refused {
        let perms = ident(p, "p", BbcCred::ApiToken, &[BbcRole::Perms]);
        assert!(
            host_with(vec![("p", perms), ("x", i.clone())], cfg()).is_err(),
            "{i:?}"
        );
    }
    let perms = || ident(p, "p", BbcCred::ApiToken, &[BbcRole::Perms]);
    // Two holders of one role, no inventory, bad workspaces, bad sizes.
    assert!(host_with(vec![("p", perms()), ("q", perms())], cfg()).is_err());
    assert!(
        host_with(
            vec![(
                "u",
                ident(
                    p,
                    "u",
                    BbcCred::OAuth(OAuthGrant::AuthorizationCode),
                    &[BbcRole::User]
                )
            )],
            cfg()
        )
        .is_err()
    );
    for c in [
        BbcConfig::default(),
        BbcConfig {
            workspaces: vec!["acme".into(), "ACME".into()],
            ..cfg()
        },
        BbcConfig {
            workspaces: vec!["../x".into()],
            ..cfg()
        },
        BbcConfig {
            page_len: 101,
            ..cfg()
        },
        BbcConfig {
            pr_page_len: 51,
            ..cfg()
        },
        BbcConfig {
            git_base: "https://tok@bitbucket.org".into(),
            ..cfg()
        },
        BbcConfig {
            git_base: "https://bitbucket.org/sub".into(),
            ..cfg()
        },
        BbcConfig {
            scaled_rest_per_hour: Some(50_000.0),
            ..cfg()
        },
        BbcConfig {
            perms_rest_per_hour: Some(0.0),
            ..cfg()
        },
        BbcConfig {
            perms_rest_per_hour: Some(20_000.0),
            ..cfg()
        },
        BbcConfig {
            pinned: BTreeMap::from([("acme".into(), "not-a-uuid".into())]),
            ..cfg()
        },
        // Two workspaces pinned to one uuid (review g3).
        BbcConfig {
            workspaces: vec!["acme".into(), "beta".into()],
            pinned: BTreeMap::from([
                (
                    "acme".into(),
                    "{a0000000-0000-4000-8000-000000000001}".into(),
                ),
                (
                    "beta".into(),
                    "{A0000000-0000-4000-8000-000000000001}".into(),
                ),
            ]),
            ..cfg()
        },
    ] {
        assert!(host_with(vec![("p", perms())], c.clone()).is_err(), "{c:?}");
    }
    assert!(host_with(vec![("p", perms())], cfg()).is_ok());
}

/// Each op charges the bucket of the identity that runs it; two roles on
/// one secret share one bucket; every charged bucket exists (§21.7).
#[test]
fn costs_follow_roles_and_buckets_exist() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    let h = host_with(
        vec![
            (
                "perms",
                ident(p, "perms", BbcCred::ApiToken, &[BbcRole::Perms]),
            ),
            (
                "inv",
                ident(p, "inv", BbcCred::AccessToken, &[BbcRole::Inventory]),
            ),
            (
                "hooks",
                ident(p, "perms", BbcCred::ApiToken, &[BbcRole::Hooks]),
            ),
        ],
        cfg(),
    )
    .unwrap();
    let ids = |op: Op| -> Vec<String> { h.cost(&op).0.into_iter().map(|(b, _)| b.0).collect() };
    assert_eq!(ids(Op::ListRepos), ["rest:inv"]);
    assert_eq!(ids(Op::ListPrs), ["rest:inv"]);
    assert_eq!(ids(Op::SyncPermsRepo), ["rest:hooks"]);
    // `hooks` and `perms` hold the same secret: one bucket, named after
    // the first identity in order.
    assert_eq!(ids(Op::Subscribe), ["hooks-mgmt:hooks"]);
    assert_eq!(ids(Op::Fetch), ["git:inv", "git-concurrency"]);
    let buckets = h.default_buckets();
    let names: BTreeSet<String> = buckets.iter().map(|b| b.id.0.clone()).collect();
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
    let rest = buckets.iter().find(|b| b.id.0 == "rest:inv").unwrap();
    assert_eq!(
        rest.kind,
        BucketKind::Window {
            limit: 800.0,
            window: Duration::from_secs(3600)
        }
    );
    let mut bud = Budget::new(buckets, TierShares::default(), 0.0).unwrap();
    for op in [Op::ListRepos, Op::SyncPermsRepo, Op::Fetch, Op::Subscribe] {
        // Never an unknown bucket (the share may still deny).
        assert!(bud.try_charge(Tier::Meta, &h.cost(&op), 0.0).is_ok());
    }
}

/// A scaled limit applies only to an access-token inventory identity.
#[test]
fn scaled_limit_only_for_access_tokens() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    let scaled = BbcConfig {
        scaled_rest_per_hour: Some(10_000.0),
        ..cfg()
    };
    let lim = |h: &BbcHost, b: &str| {
        h.default_buckets()
            .into_iter()
            .find(|x| x.id.0 == b)
            .map(|x| x.kind)
            .unwrap()
    };
    let h = host_with(
        vec![
            (
                "perms",
                ident(p, "perms", BbcCred::ApiToken, &[BbcRole::Perms]),
            ),
            (
                "inv",
                ident(p, "inv", BbcCred::AccessToken, &[BbcRole::Inventory]),
            ),
        ],
        scaled.clone(),
    )
    .unwrap();
    let hour = Duration::from_secs(3600);
    assert_eq!(
        lim(&h, "rest:inv"),
        BucketKind::Window {
            limit: 8000.0,
            window: hour
        }
    );
    assert_eq!(
        lim(&h, "rest:perms"),
        BucketKind::Window {
            limit: 800.0,
            window: hour
        }
    );
    let h = host_with(
        vec![(
            "perms",
            ident(p, "perms", BbcCred::ApiToken, &[BbcRole::Perms]),
        )],
        scaled,
    )
    .unwrap();
    assert_eq!(
        lim(&h, "rest:perms"),
        BucketKind::Window {
            limit: 800.0,
            window: hour
        }
    );
}

/// R78: the perms identity's hourly limit is configurable (1000/h for
/// the permission endpoints is an inference). With one token for both
/// roles, the shared bucket takes it; a separate inventory keeps 1000/h.
#[test]
fn perms_limit_is_configurable() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    let c = BbcConfig {
        perms_rest_per_hour: Some(500.0),
        ..cfg()
    };
    let lim = |h: &BbcHost, b: &str| {
        h.default_buckets()
            .into_iter()
            .find(|x| x.id.0 == b)
            .map(|x| x.kind)
            .unwrap()
    };
    let hour = Duration::from_secs(3600);
    let w = |limit| BucketKind::Window {
        limit,
        window: hour,
    };
    let perms = || ident(p, "perms", BbcCred::ApiToken, &[BbcRole::Perms]);
    let h = host_with(
        vec![
            ("perms", perms()),
            (
                "inv",
                ident(p, "inv", BbcCred::ApiToken, &[BbcRole::Inventory]),
            ),
        ],
        c.clone(),
    )
    .unwrap();
    assert_eq!(lim(&h, "rest:perms"), w(400.0));
    assert_eq!(lim(&h, "rest:inv"), w(800.0));
    let h = host_with(vec![("perms", perms())], c).unwrap();
    assert_eq!(lim(&h, "rest:perms"), w(400.0));
    // Unset: the inferred default.
    let h = host_with(vec![("perms", perms())], cfg()).unwrap();
    assert_eq!(lim(&h, "rest:perms"), w(800.0));
}

/// R87 (R78 review L4): with one token for both roles, its one bucket also
/// meters listings and per-poll repo reads, which Bitbucket documents at
/// 1000/h for `/2.0/repositories/*`: a `perms_rest_per_hour` above that
/// does not raise the shared bucket. With a separate inventory token the
/// perms bucket takes the configured limit.
#[test]
fn perms_limit_above_1000_does_not_raise_a_shared_bucket() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    let c = BbcConfig {
        perms_rest_per_hour: Some(5000.0),
        ..cfg()
    };
    let lim = |h: &BbcHost, b: &str| {
        h.default_buckets()
            .into_iter()
            .find(|x| x.id.0 == b)
            .map(|x| x.kind)
            .unwrap()
    };
    let w = |limit| BucketKind::Window {
        limit,
        window: Duration::from_secs(3600),
    };
    let perms = || ident(p, "perms", BbcCred::ApiToken, &[BbcRole::Perms]);
    let h = host_with(vec![("perms", perms())], c.clone()).unwrap();
    assert_eq!(lim(&h, "rest:perms"), w(800.0), "shared: capped at 1000/h");
    let h = host_with(
        vec![
            ("perms", perms()),
            (
                "inv",
                ident(p, "inv", BbcCred::ApiToken, &[BbcRole::Inventory]),
            ),
        ],
        c,
    )
    .unwrap();
    assert_eq!(lim(&h, "rest:perms"), w(4000.0), "separate: as configured");
}

/// Header-learned limits only ever lower the bucket (§5.1, §21.7).
#[test]
fn learned_limits_only_lower() {
    let d = tempfile::tempdir().unwrap();
    let h = host_with(
        vec![(
            "p",
            ident(d.path(), "p", BbcCred::ApiToken, &[BbcRole::Perms]),
        )],
        cfg(),
    )
    .unwrap();
    let mut bud = Budget::new(h.default_buckets(), TierShares::default(), 0.0).unwrap();
    let b = BucketId("rest:p".into());
    let sig = |l: f64| LimitSignal {
        bucket: b.clone(),
        limit: Some(l),
        near_limit: false,
    };
    apply_limit_signals(&mut bud, &[sig(5000.0)]);
    assert_eq!(bud.limit(&b), Some(800.0));
    apply_limit_signals(&mut bud, &[sig(500.0)]);
    assert_eq!(bud.limit(&b), Some(400.0));
    apply_limit_signals(&mut bud, &[sig(1000.0), sig(f64::NAN), sig(-1.0)]);
    assert_eq!(bud.limit(&b), Some(400.0));
}

#[test]
fn next_link_guard() {
    let d = tempfile::tempdir().unwrap();
    let h = host_with(
        vec![(
            "p",
            ident(d.path(), "p", BbcCred::ApiToken, &[BbcRole::Perms]),
        )],
        cfg(),
    )
    .unwrap();
    let path = "/2.0/repositories/%7Bws%7D";
    let params = [
        ("pagelen", "100".to_string()),
        ("sort", "created_on".to_string()),
    ];
    let ok = |n: &str| h.check_next(n, path, &params, 1).is_ok();
    assert!(ok(
        "https://api.bitbucket.org/2.0/repositories/%7Bws%7D?pagelen=100&sort=created_on&page=2"
    ));
    // Braces raw, parameters reordered: same link.
    assert!(ok(
        "https://api.bitbucket.org/2.0/repositories/{ws}?page=2&sort=created_on&pagelen=100"
    ));
    for bad in [
        "https://evil.example.test/2.0/repositories/%7Bws%7D?pagelen=100&sort=created_on&page=2",
        "http://api.bitbucket.org/2.0/repositories/%7Bws%7D?pagelen=100&sort=created_on&page=2",
        "https://tok@api.bitbucket.org/2.0/repositories/%7Bws%7D?pagelen=100&sort=created_on&page=2",
        "https://api.bitbucket.org/2.0/repositories/%7Bother%7D?pagelen=100&sort=created_on&page=2",
        "https://api.bitbucket.org/2.0/repositories/%7Bws%7D?pagelen=100&sort=created_on&page=3",
        "https://api.bitbucket.org/2.0/repositories/%7Bws%7D?pagelen=100&sort=created_on&page=1",
        "https://api.bitbucket.org/2.0/repositories/%7Bws%7D?pagelen=100&sort=created_on",
        "https://api.bitbucket.org/2.0/repositories/%7Bws%7D?pagelen=100&page=2",
        "https://api.bitbucket.org/2.0/repositories/%7Bws%7D?pagelen=100&sort=created_on&page=2&q=x",
        "https://api.bitbucket.org/2.0/repositories/%7Bws%7D?pagelen=100&sort=-created_on&page=2",
        "/2.0/repositories/%7Bws%7D?pagelen=100&sort=created_on&page=2",
    ] {
        assert!(!ok(bad), "{bad}");
    }
}

/// Git credentials: Basic with the fixed username of the credential type,
/// never the account's name (§21.2, [BCX3]).
#[test]
fn git_credentials_use_fixed_usernames() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    let h = host_with(
        vec![
            (
                "perms",
                ident(p, "perms", BbcCred::ApiToken, &[BbcRole::Perms]),
            ),
            (
                "inv",
                ident(p, "inv", BbcCred::AccessToken, &[BbcRole::Inventory]),
            ),
        ],
        cfg(),
    )
    .unwrap();
    let basic = |iid: &str| {
        h.git_cred(&IdentityId(iid.into()))
            .unwrap()
            .authorization
            .unwrap()
            .expose()
            .to_string()
    };
    assert_eq!(
        basic("perms"),
        format!(
            "Basic {}",
            base64(b"x-bitbucket-api-token-auth:perms-token")
        )
    );
    assert_eq!(
        basic("inv"),
        format!("Basic {}", base64(b"x-token-auth:inv-token"))
    );
    assert!(h.git_cred(&iid("nobody")).is_err());
}

#[test]
fn remember_seeds_locations_only_for_configured_workspaces() {
    let d = tempfile::tempdir().unwrap();
    let h = host_with(
        vec![(
            "p",
            ident(d.path(), "p", BbcCred::ApiToken, &[BbcRole::Perms]),
        )],
        cfg(),
    )
    .unwrap();
    let u = "{11111111-2222-3333-4444-555555555555}";
    let meta = |repo: &str, repo_id: &str| RepoMeta {
        key: RepoKey::new(HostId::new("bbc").unwrap(), HostRepoId::new(repo).unwrap()),
        repo_id: repo_id.into(),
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
    assert!(h.remember(&meta(u, "bbc/acme/app")));
    assert!(!h.remember(&meta(u, "bbc/other/app")));
    assert!(!h.remember(&meta(u, "bbc/acme/../x")));
    assert!(!h.remember(&meta(
        "{11111111-2222-3333-4444-55555555555A}",
        "bbc/acme/app"
    )));
    assert!(!h.remember(&meta("42", "bbc/acme/app")));
    assert!(h.rec(&HostRepoId::new(u).unwrap()).is_ok());
    // An unknown uuid is `Transient`, never "gone".
    let other = HostRepoId::new("{11111111-2222-3333-4444-666666666666}").unwrap();
    assert_eq!(
        h.rec(&other).unwrap_err().class(),
        crate::error::ErrorClass::Transient
    );
}

/// Without the right role or state, permission, user and hook methods
/// fail closed: an error, never an empty "complete" snapshot (which would
/// read as "nobody may read"), and a delivery without an event key polls.
#[test]
fn methods_fail_closed_without_role_or_state() {
    use crate::host::testing::now_or_never;
    let d = tempfile::tempdir().unwrap();
    let h = host_with(
        vec![(
            "p",
            ident(d.path(), "p", BbcCred::ApiToken, &[BbcRole::Perms]),
        )],
        cfg(),
    )
    .unwrap();
    let id = h.identity_for(BbcRole::Perms).unwrap();
    let repo = HostRepoId::new("{11111111-2222-3333-4444-555555555555}").unwrap();
    assert!(now_or_never(h.sync_perms_repo(&id, &repo)).is_err());
    let user = UserCredHandle {
        identity: iid("p"),
        account: HostAccount {
            host: h.id().clone(),
            account: "{11111111-2222-3333-4444-555555555555}".into(),
        },
    };
    assert!(now_or_never(h.sync_perms_user(&user)).is_err());
    let target = ReceiverTarget {
        url: "https://hooks.example.test/bbc".into(),
        secret: None,
    };
    assert!(now_or_never(h.subscribe(&id, &SubScope::Workspace("acme".into()), &target)).is_err());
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
}

#[test]
fn receiver_urls_must_be_publicly_routable() {
    use super::hooks::publicly_routable;
    for ok in [
        "https://hooks.example.com/bbc",
        "https://hooks.example.com:8443/x",
        "https://203.0.113.0.example.org/x",
        "https://8.8.8.8/x",
        "https://[2001:4860::1]/x",
    ] {
        assert!(publicly_routable(ok), "{ok}");
    }
    for bad in [
        "http://hooks.example.com/x",
        "https://localhost/x",
        "https://127.0.0.1/x",
        "https://10.0.0.1/x",
        "https://172.16.5.4/x",
        "https://192.168.1.1/x",
        "https://169.254.1.1/x",
        "https://100.64.0.1/x",
        "https://0.0.0.0/x",
        "https://[::1]/x",
        "https://[fd00::1]/x",
        "https://[fe80::1]/x",
        "https://[::ffff:10.0.0.1]/x",
        "https://intranet/x",
        "https://svc.internal/x",
        "https://box.local/x",
        "https://hooks.example.test/x",
        "https://user:pw@hooks.example.com/x",
        "not a url",
    ] {
        assert!(!publicly_routable(bad), "{bad}");
    }
}

/// R115 review M1: only a listing shift is a failed attempt at a repo in
/// mode R; a 5xx, a network failure or an unresolved workspace is a host
/// fault. Mutation: "every `Transient` is a shift".
#[test]
fn only_a_listing_shift_is_a_shift() {
    let p = "/2.0/workspaces/w/permissions/repositories/r";
    for e in [
        HostError::Transient {
            detail: format!("{p}: {SHIFTED}{RETRY}"),
        },
        HostError::Transient {
            detail: format!("{p}: {SHIFTED} (page 2 read again differs){RETRY}"),
        },
        repeated(p, "k"),
    ] {
        assert!(is_listing_shift(&e), "{e}");
    }
    // What the shared classifier makes of a 503 and of a dropped
    // connection (status 0) on this endpoint.
    let classified = |status| {
        let o = crate::error::Observation::new(
            status,
            RequestContext::SyncIdentity {
                identity: iid("perms"),
            },
            p,
        );
        match crate::error::classify(crate::caps::HostKind::Bbc, &o) {
            crate::error::Classified::Err(e) => e,
            _ => panic!("{status} classified as success"),
        }
    };
    for e in [
        classified(503),
        classified(0),
        HostError::Transient {
            detail: format!("{p}: connection reset"),
        },
        HostError::Transient {
            detail: "bbc workspace \"w\" not resolved yet; waiting for the inventory".into(),
        },
        HostError::Protocol {
            detail: format!("{p}: {SHIFTED}{RETRY}"),
        },
    ] {
        assert!(!is_listing_shift(&e), "{e}");
    }
}
