//! Opt-in live contract test against a real GitHub organisation
//! (`docs/design/scm-github.md` §14.3). **Skipped** (and never touches the
//! network) unless the organisation and one credential are set:
//!
//! - `LANTERNFISH_LIVE_GITHUB_ORG`: the organisation login;
//! - either `LANTERNFISH_LIVE_GITHUB_TOKEN_FILE` (a personal access token,
//!   classic or fine-grained, of an organisation owner; mode 0600), or
//!   `LANTERNFISH_LIVE_GITHUB_APP_ID` (client id or app id) with
//!   `LANTERNFISH_LIVE_GITHUB_APP_KEY_FILE` (the App's PEM key, mode 0600).
//!
//! Optional:
//! - `LANTERNFISH_LIVE_GITHUB_ORG_ID`: the organisation's numeric id. When
//!   set the pin is asserted; when unset the test reads it and prints it
//!   for the operator's config;
//! - `LANTERNFISH_LIVE_GITHUB_API` (default `https://api.github.com`) and
//!   `LANTERNFISH_LIVE_GITHUB_DEPLOYMENT` (`cloud` | `server`; required for
//!   any origin other than `https://api.github.com`);
//! - `LANTERNFISH_LIVE_GITHUB_USER_TOKEN_FILE` with
//!   `LANTERNFISH_LIVE_GITHUB_USER_ID`: one user's own token (mode 0600) and
//!   that user's numeric id, for the user-centric cross-check (Q5);
//! - `LANTERNFISH_LIVE_GITHUB_MAX_REPOS` (default 25): repositories whose
//!   permissions are read (each costs at least three calls).
//!
//! **Read-only**: every call is a GET, except in App mode the installation
//! token mints (a POST that creates a one-hour token and changes nothing on
//! the host). It never creates a hook. Tokens are never printed or
//! written anywhere. It asserts the shapes the fixtures tag `docs` or
//! `inferred` (listings page under the `link` guard, `total_count` holds,
//! every collaborator row carries `permissions`, the bracketing repository
//! reads agree) and **prints, without asserting,** what answers the stand
//! questions Q2, Q3, Q5, Q8, Q21 and Q22.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use common::block_on;
use lanternfish_scm::cred::{CredKind, CredentialRecord, IdentityRole, SecretRef};
use lanternfish_scm::error::{ErrorClass, HostError};
use lanternfish_scm::host::{CodeHost, Identity, UserCredHandle};
use lanternfish_scm::hosts::github::wire::{self, WInstallation, WOrg};
use lanternfish_scm::hosts::github::{
    AppKey, Deployment, GhCred, GhOrg, GhRole, GitHubConfig, GitHubHost, GitHubIdentity, loss,
};
use lanternfish_scm::http::{HeaderValue, Request, Response, Transport, UreqTransport, origin_of};
use lanternfish_scm::model::{
    HostAccount, HostId, IdentityId, LossReason, PermSnapshot, Subject, UnixMillis, Visibility,
};

const ORG: &str = "LANTERNFISH_LIVE_GITHUB_ORG";
const TOKEN_FILE: &str = "LANTERNFISH_LIVE_GITHUB_TOKEN_FILE";
const APP_ID: &str = "LANTERNFISH_LIVE_GITHUB_APP_ID";
const APP_KEY_FILE: &str = "LANTERNFISH_LIVE_GITHUB_APP_KEY_FILE";
const ORG_ID: &str = "LANTERNFISH_LIVE_GITHUB_ORG_ID";
const API: &str = "LANTERNFISH_LIVE_GITHUB_API";
const DEPLOYMENT: &str = "LANTERNFISH_LIVE_GITHUB_DEPLOYMENT";
const USER_TOKEN_FILE: &str = "LANTERNFISH_LIVE_GITHUB_USER_TOKEN_FILE";
const USER_ID: &str = "LANTERNFISH_LIVE_GITHUB_USER_ID";
const MAX_REPOS: &str = "LANTERNFISH_LIVE_GITHUB_MAX_REPOS";

/// A secret file must be a regular file readable by its owner only.
fn secret_file(var: &str) -> PathBuf {
    let p = PathBuf::from(std::env::var(var).unwrap());
    let md = std::fs::metadata(&p).unwrap_or_else(|e| panic!("{var}: {e}"));
    assert!(md.is_file(), "{var} is not a regular file");
    assert_eq!(
        md.permissions().mode() & 0o077,
        0,
        "{var} must be mode 0600 or stricter"
    );
    p
}

fn read_secret(var: &str) -> String {
    std::fs::read_to_string(secret_file(var))
        .unwrap()
        .trim_end_matches(['\n', '\r'])
        .to_string()
}

/// One GET outside the adapter (bootstrap and the Q21 comparison), with
/// the pinned headers. The token travels only in the sensitive header.
fn raw_get(t: &UreqTransport, path: &str, bearer: &str) -> Response {
    let mut r = Request::get(path);
    r.headers.push((
        "Authorization".into(),
        HeaderValue::sensitive(format!("Bearer {bearer}")),
    ));
    r.headers
        .push(("Accept".into(), HeaderValue::plain(wire::ACCEPT)));
    r.headers.push((
        "X-GitHub-Api-Version".into(),
        HeaderValue::plain(wire::API_VERSION),
    ));
    r.headers
        .push(("User-Agent".into(), HeaderValue::plain(wire::USER_AGENT)));
    block_on(t.send(r)).unwrap_or_else(|e| panic!("GET {path}: {e}"))
}

/// Every id of a paged array listing (diagnostics only; at most 50 pages).
fn raw_ids(t: &UreqTransport, path: &str, bearer: &str) -> Option<BTreeSet<i64>> {
    #[derive(serde::Deserialize)]
    struct Row {
        id: i64,
    }
    let mut out = BTreeSet::new();
    for page in 1..=50 {
        let sep = if path.contains('?') { '&' } else { '?' };
        let r = raw_get(t, &format!("{path}{sep}per_page=100&page={page}"), bearer);
        if r.status != 200 {
            eprintln!("  {path}: status {}", r.status);
            return None;
        }
        let rows: Vec<Row> = serde_json::from_slice(&r.body).expect("listing JSON");
        out.extend(rows.iter().map(|r| r.id));
        if wire::link_next(r.header("link"))
            .expect("link header")
            .is_none()
        {
            return Some(out);
        }
    }
    eprintln!("  {path}: more than 50 pages; not compared");
    None
}

fn names(s: &PermSnapshot) -> Vec<String> {
    s.lossy
        .iter()
        .map(|l| match l {
            LossReason::Other(o) => o.clone(),
            o => format!("{o:?}"),
        })
        .collect()
}

#[test]
fn live_github_contract() {
    let org = std::env::var(ORG).ok();
    let pat = std::env::var_os(TOKEN_FILE).is_some();
    let app = std::env::var_os(APP_ID).is_some() && std::env::var_os(APP_KEY_FILE).is_some();
    let Some(org) = org.filter(|_| pat || app) else {
        eprintln!(
            "skipped: set {ORG} and either {TOKEN_FILE} or {APP_ID} with {APP_KEY_FILE} to run the live GitHub contract test"
        );
        return;
    };
    assert!(
        !(pat && app),
        "set either {TOKEN_FILE} or the App variables, not both"
    );
    let api = std::env::var(API).unwrap_or_else(|_| "https://api.github.com".into());
    let origin = origin_of(&api).expect("API origin must be http(s) without userinfo");
    assert!(origin.starts_with("https://"), "refusing a non-https API");
    let deployment = match std::env::var(DEPLOYMENT).ok().as_deref() {
        Some("server") => Deployment::Server,
        Some("cloud") => Deployment::Cloud,
        None if origin == "https://api.github.com" => Deployment::Cloud,
        other => panic!("{DEPLOYMENT} must be cloud or server (got {other:?})"),
    };
    let prefix = if deployment == Deployment::Server {
        "/api/v3"
    } else {
        ""
    };
    let transport =
        Arc::new(UreqTransport::new(&origin, Duration::from_secs(30), 16 << 20).unwrap());
    let now_s = UnixMillis::now().0 / 1000;

    // 0. The organisation id (pin), read or asserted.
    let read_id = if app {
        let key = AppKey::from_pem(&read_secret(APP_KEY_FILE)).expect("App key");
        let jwt = key
            .jwt(&std::env::var(APP_ID).unwrap(), now_s)
            .expect("JWT");
        let r = raw_get(
            &transport,
            &format!("{prefix}/orgs/{org}/installation"),
            jwt.expose(),
        );
        assert_eq!(r.status, 200, "the App is not installed on {org}");
        let i: WInstallation = serde_json::from_slice(&r.body).expect("installation JSON");
        eprintln!(
            "installation {} on {org}: repository_selection {:?}, permissions {:?}",
            i.id, i.repository_selection, i.permissions
        );
        i.account.expect("installation account").id
    } else {
        let r = raw_get(
            &transport,
            &format!("{prefix}/orgs/{org}"),
            &read_secret(TOKEN_FILE),
        );
        assert_eq!(r.status, 200, "GET /orgs/{org}: {}", r.status);
        let o: WOrg = serde_json::from_slice(&r.body).expect("org JSON");
        o.id
    };
    let org_id = match std::env::var(ORG_ID) {
        Ok(s) => {
            let want: i64 = s.parse().expect("ORG_ID is a number");
            assert_eq!(read_id, want, "the organisation pin does not hold");
            want
        }
        Err(_) => {
            eprintln!(
                "organisation {org} has id {read_id}: set [[host.github.org]] id = {read_id}"
            );
            read_id
        }
    };

    let host_id = HostId::new("gh-live").unwrap();
    let sync = IdentityId("sync".into());
    let user = match (
        std::env::var_os(USER_TOKEN_FILE).is_some(),
        std::env::var(USER_ID),
    ) {
        (true, Ok(u)) => Some((
            IdentityId("user".into()),
            u.parse::<u64>().expect("USER_ID is a number"),
        )),
        _ => None,
    };
    let build = |downscope: bool| {
        let (secret, cred) = if app {
            (
                SecretRef::File(secret_file(APP_KEY_FILE)),
                GhCred::App {
                    app_id: std::env::var(APP_ID).unwrap(),
                },
            )
        } else {
            (SecretRef::File(secret_file(TOKEN_FILE)), GhCred::Pat)
        };
        let mut ids = BTreeMap::from([(
            sync.clone(),
            GitHubIdentity {
                secret,
                cred,
                role: GhRole::Sync,
                account_id: None,
            },
        )]);
        if let Some((iid, acct)) = &user {
            ids.insert(
                iid.clone(),
                GitHubIdentity {
                    secret: SecretRef::File(secret_file(USER_TOKEN_FILE)),
                    cred: GhCred::UserToken,
                    role: GhRole::User,
                    account_id: Some(*acct),
                },
            );
        }
        let git_base = if deployment == Deployment::Server || origin != "https://api.github.com" {
            origin.clone()
        } else {
            "https://github.com".into()
        };
        GitHubHost::new(
            host_id.clone(),
            transport.clone(),
            ids,
            GitHubConfig {
                deployment,
                git_base,
                orgs: vec![GhOrg {
                    login: org.clone(),
                    id: org_id as u64,
                }],
                downscope_token: downscope,
                ..GitHubConfig::default()
            },
        )
        .expect("host config")
    };
    let record = |kind: CredKind, secret: SecretRef| CredentialRecord {
        id: sync.clone(),
        host: host_id.clone(),
        role: IdentityRole::Sync,
        principal: None,
        kind,
        secret,
        scopes: vec![],
        expires_at: None,
    };
    let (kind, secret) = if app {
        (
            CredKind::GitHubApp,
            SecretRef::File(secret_file(APP_KEY_FILE)),
        )
    } else {
        (CredKind::Pat, SecretRef::File(secret_file(TOKEN_FILE)))
    };

    // 1. The credential as registration checks it. In App mode this mints
    // the narrowed read-only token and reads one collaborator page with it
    // (Q8, F69); if that is refused, a full token is tried.
    let mut host = build(true);
    let report = block_on(host.validate_credential(&record(kind, secret.clone())))
        .expect("validate_credential");
    eprintln!(
        "validation (downscope_token = true): accepted {}, warnings {:?}, rejections {:?}",
        report.accepted, report.warnings, report.rejections
    );
    if app {
        let narrowed_refused = report
            .rejections
            .iter()
            .any(|r| r.contains("narrowed token cannot read collaborators"));
        eprintln!(
            "Q8: the narrowed read-only token {} list collaborators",
            if narrowed_refused { "CANNOT" } else { "can" }
        );
        if !report.accepted {
            host = build(false);
            let full = block_on(host.validate_credential(&record(kind, secret.clone())))
                .expect("validate_credential (full token)");
            eprintln!(
                "validation (downscope_token = false): accepted {}, rejections {:?}",
                full.accepted, full.rejections
            );
            assert!(full.accepted, "credential refused even with a full token");
            if narrowed_refused {
                eprintln!("Q8: set downscope_token = false for this App");
            }
        }
    } else {
        assert!(
            report.accepted,
            "credential refused: {:?}",
            report.rejections
        );
    }
    let id = Identity {
        id: sync.clone(),
        host: host_id.clone(),
    };

    // 2. The whole listing under the paging guard (and total_count in App
    // mode).
    let repos = common::all_repos(&host, &id);
    let mut by_vis: BTreeMap<String, usize> = BTreeMap::new();
    for m in &repos {
        *by_vis.entry(format!("{:?}", m.visibility)).or_default() += 1;
    }
    eprintln!("listed {} repositories: {by_vis:?}", repos.len());
    eprintln!(
        "Q22: {} internal repositories in the {} listing (PAT mode answers Q22; F71)",
        by_vis.get("Internal").copied().unwrap_or(0),
        if app {
            "installation"
        } else {
            "/orgs/{org}/repos?type=all"
        }
    );

    // 3. Repo-centric permissions on a sample: the bracketed read.
    let max: usize = std::env::var(MAX_REPOS)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(25);
    host.begin_perm_round();
    let mut snaps: Vec<(String, PermSnapshot)> = Vec::new();
    let (mut unreadable, mut losses) = (0, BTreeMap::<String, usize>::new());
    for m in repos.iter().take(max) {
        match block_on(host.sync_perms_repo(&id, &m.key.repo)) {
            Ok(s) => {
                let l = names(&s);
                assert!(
                    !l.contains(&loss::PERMISSIONS_MISSING.to_string()),
                    "{}: a collaborator row without permissions",
                    m.repo_id
                );
                assert!(s.grants.iter().all(|g| matches!(
                    g.subject,
                    Subject::Account(_) | Subject::Anonymous | Subject::AllAuthenticated
                )));
                assert_eq!(s.visibility, Some(m.visibility), "{}", m.repo_id);
                for x in l {
                    *losses.entry(x).or_default() += 1;
                }
                snaps.push((m.repo_id.clone(), s));
            }
            Err(e) if e.class() == ErrorClass::PermsUnreadable => unreadable += 1,
            Err(e @ HostError::Throttled { .. }) => {
                eprintln!("stopped at a rate limit: {e}");
                break;
            }
            Err(e) => panic!("{}: {e}", m.repo_id),
        }
    }
    eprintln!(
        "permissions: {} snapshots, {unreadable} unreadable (PermsUnreadable), losses {losses:?}",
        snaps.len()
    );
    if let Some((r, s)) = snaps
        .iter()
        .find(|(_, s)| s.visibility == Some(Visibility::Internal))
    {
        eprintln!(
            "Q2/Q3: internal {r}: {} accounts granted (listed rows plus owning-org members)",
            s.grants.len()
        );
    }

    // 4. Q21: the caller-relative collaborator listing against the member
    // and outside-collaborator listings, on one private repository.
    if let Some((r, s)) = snaps
        .iter()
        .find(|(_, s)| s.visibility == Some(Visibility::Private))
    {
        let bearer = if app {
            host.cached_token(0)
                .expect("installation token")
                .token
                .expose()
                .to_string()
        } else {
            read_secret(TOKEN_FILE)
        };
        let listed: BTreeSet<i64> = s
            .grants
            .iter()
            .filter_map(|g| match &g.subject {
                Subject::Account(a) => a.parse().ok(),
                _ => None,
            })
            .collect();
        let (_, members) = block_on(host.org_members(&id, 0)).expect("member list");
        let outside = raw_ids(
            &transport,
            &format!("{prefix}/orgs/{org}/outside_collaborators"),
            &bearer,
        );
        match (members, outside) {
            (Some(m), Some(o)) => {
                let known: BTreeSet<i64> = m.union(&o).copied().collect();
                eprintln!(
                    "Q21: {r}: {} listed; {} members, {} outside collaborators; listed but neither: {}; members not listed: {}",
                    listed.len(),
                    m.len(),
                    o.len(),
                    listed.difference(&known).count(),
                    m.difference(&listed).count()
                );
            }
            (m, o) => eprintln!(
                "Q21: {r}: {} listed; member list readable {}, outside collaborators readable {}",
                listed.len(),
                m.is_some(),
                o.is_some()
            ),
        }
    }

    // 5. Optional user-centric cross-check (Q5), printed only.
    if let Some((iid, acct)) = user {
        let u = block_on(host.sync_perms_user(&UserCredHandle {
            identity: iid,
            account: HostAccount {
                host: host_id.clone(),
                account: acct.to_string(),
            },
        }))
        .expect("user-centric listing");
        let listed: BTreeSet<_> = u.grants.iter().map(|g| g.unit.repo().clone()).collect();
        let me = Subject::Account(acct.to_string());
        let granted: BTreeSet<_> = snaps
            .iter()
            .filter(|(_, s)| s.visibility == Some(Visibility::Private))
            .filter(|(_, s)| s.grants.iter().any(|g| g.subject == me))
            .filter_map(|(_, s)| s.grants.first().map(|g| g.unit.repo().clone()))
            .collect();
        eprintln!(
            "Q5: user listing complete {} ({:?}); private repos granted repo-centrically {}, of them not in the user listing {}",
            u.complete,
            names(&u),
            granted.len(),
            granted.difference(&listed).count()
        );
    }
}
