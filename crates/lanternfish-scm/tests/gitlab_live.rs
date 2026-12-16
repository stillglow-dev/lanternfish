//! Opt-in live contract test against the GitLab CE stand
//! (`ops/e2e-gitlab`, design `docs/design/scm-gitlab.md` GL§14.4).
//! **Skipped** (and never touches the network) unless both are set:
//!
//! - `LANTERNFISH_STAND_GITLAB_URL`: a loopback origin, normally
//!   `http://127.0.0.1:18929`;
//! - `LANTERNFISH_STAND_GITLAB_TOKEN`: path to a file (mode 0600) holding
//!   the PAT of the dedicated sync administrator `lfsync` (`read_api`,
//!   `read_repository`, `sudo`) that `ops/e2e-gitlab/seed.sh` writes. The
//!   token is never printed.
//!
//! Optional: `LANTERNFISH_STAND_GITLAB_ACCOUNTS` (`accounts.tsv` from
//! `seed.sh`; default: next to the token file) and
//! `LANTERNFISH_STAND_EXPECTED` (default: the vendored `expected.tsv`).
//!
//! Read-only: it never registers a hook or changes anything. It asserts
//! the stand matrix in both directions (repo-centric readers, and each
//! user's Sudo listing expanded by the internal path plus public repos)
//! and prints an answer for each GL§15 question it can observe.
//!
//! Also asserted: every plain user's snapshot is complete; GitLab's own
//! answer (repository tree under Sudo) never contradicts a grant, and a
//! read it allows that the adapter withholds is disclosed; the
//! merge-request heads of monorepo.
//!
//! Status: run against GitLab CE 19.6.2 (docs/status/gitlab-live.md).

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use common::{all_repos, block_on, loopback};
use lanternfish_scm::cred::{CredKind, CredentialRecord, IdentityRole, SecretRef};
use lanternfish_scm::error::HostError;
use lanternfish_scm::host::{CodeHost, Identity, UserCredHandle};
use lanternfish_scm::hosts::gitlab::{
    GitLabConfig, GitLabHost, GitLabIdentity, KnownRepo, UserOutcome, expand_internal, loss,
};
use lanternfish_scm::http::{HeaderValue, Request, Transport, UreqTransport, origin_of};
use lanternfish_scm::model::{
    GuestAudience, HostAccount, HostId, IdentityId, LossReason, RepoKey, Subject, UnixMillis,
    Visibility,
};
use lanternfish_scm::readers::{ANONYMOUS, Universe, parse_expected, repo_readers};

const URL: &str = "LANTERNFISH_STAND_GITLAB_URL";
const TOKEN: &str = "LANTERNFISH_STAND_GITLAB_TOKEN";
const ACCOUNTS: &str = "LANTERNFISH_STAND_GITLAB_ACCOUNTS";
const USERS: [&str; 6] = ["alice", "bob", "carol", "dave", "erin", "frank"];
const SCOPES: [&str; 3] = ["read_api", "read_repository", "sudo"];

/// A token file must be a regular file readable by its owner only.
fn token_file(p: &str) -> PathBuf {
    let p = PathBuf::from(p);
    let md = std::fs::metadata(&p).unwrap_or_else(|e| panic!("{TOKEN}: {e}"));
    assert!(md.is_file(), "{TOKEN} is not a regular file");
    assert_eq!(
        md.permissions().mode() & 0o077,
        0,
        "{TOKEN} must be mode 0600 or stricter"
    );
    p
}

/// `gitlab<TAB>name<TAB>id` rows: name -> id.
fn accounts(path: &PathBuf) -> BTreeMap<String, String> {
    std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .lines()
        .filter_map(|l| {
            let mut c = l.split('\t');
            match (c.next(), c.next(), c.next()) {
                (Some("gitlab"), Some(n), Some(i)) => Some((n.to_string(), i.to_string())),
                _ => None,
            }
        })
        .collect()
}

#[test]
fn live_gitlab_contract() {
    let (Ok(url), Ok(tok)) = (std::env::var(URL), std::env::var(TOKEN)) else {
        eprintln!("skipped: set {URL} and {TOKEN} to run the live GitLab contract test");
        return;
    };
    let origin = origin_of(&url).expect("stand URL must be http(s) without userinfo");
    assert!(
        loopback(&origin),
        "refusing non-loopback stand URL {origin}"
    );
    let tok = token_file(&tok);
    let acc_path = std::env::var(ACCOUNTS)
        .map(PathBuf::from)
        .unwrap_or_else(|_| tok.with_file_name("accounts.tsv"));
    let ids = accounts(&acc_path);
    let name_of = |id: &str| {
        ids.iter()
            .find(|(_, v)| v.as_str() == id)
            .map_or_else(|| format!("?{id}"), |(n, _)| n.clone())
    };
    let expected_text = match std::env::var("LANTERNFISH_STAND_EXPECTED") {
        Ok(p) => std::fs::read_to_string(p).expect("read expected.tsv"),
        Err(_) => include_str!("fixtures/gitlab/expected.tsv").to_string(),
    };
    let expected = parse_expected(&expected_text).expect("parse expected.tsv");

    let transport =
        Arc::new(UreqTransport::new(&origin, Duration::from_secs(60), 16 << 20).unwrap());
    let iid = IdentityId("sync".into());
    let host_id = HostId::new("gitlab").unwrap();
    let host = GitLabHost::new(
        host_id.clone(),
        transport.clone(),
        BTreeMap::from([(
            iid.clone(),
            GitLabIdentity {
                secret: SecretRef::File(tok.clone()),
                kind: CredKind::Pat,
                scopes: SCOPES.iter().map(|s| s.to_string()).collect(),
            },
        )]),
        // `LANTERNFISH_STAND_PAGE_SIZE` (1..=100) forces multi-page
        // listings (inventory, Sudo listings, `members/all`) on a small stand.
        GitLabConfig {
            page_size: page_size(),
            ..GitLabConfig::default()
        },
    )
    .unwrap();
    let id = Identity {
        id: iid.clone(),
        host: host_id.clone(),
    };

    // Credential and version (GL§11, GL§4.3; N9).
    let report = block_on(host.validate_credential(&CredentialRecord {
        id: iid.clone(),
        host: host_id.clone(),
        role: IdentityRole::Sync,
        principal: None,
        kind: CredKind::Pat,
        secret: SecretRef::File(tok.clone()),
        scopes: SCOPES.iter().map(|s| s.to_string()).collect(),
        expires_at: None,
    }))
    .expect("validate_credential");
    eprintln!("validate_credential: {report:?}");
    assert!(report.accepted, "{:?}", report.rejections);
    let admin = block_on(host.self_check(&iid)).expect("self_check");
    let version = block_on(host.version(&iid)).expect("version");
    let (t, known) = block_on(host.threshold(&iid)).expect("threshold");
    eprintln!(
        "GitLab version {version:?}; read threshold T={t} (known: {known}); admin id {admin}"
    );

    // Inventory (Q3, N2).
    let started = std::time::Instant::now();
    let inv: BTreeMap<RepoKey, _> = all_repos(&host, &id)
        .into_iter()
        .map(|m| (m.key.clone(), m))
        .collect();
    eprintln!(
        "inventory: {} projects in {:?}",
        inv.len(),
        started.elapsed()
    );
    let by_name: BTreeMap<String, RepoKey> = inv
        .values()
        .map(|m| {
            (
                m.repo_id.rsplit('/').next().unwrap().to_string(),
                m.key.clone(),
            )
        })
        .collect();
    eprintln!(
        "Q3 (admin lists every project): seeded acme projects listed: {:?}",
        by_name.keys().collect::<Vec<_>>()
    );
    eprintln!(
        "N2 (pending deletion stays listed for an admin): doomed listed by the adapter = {} (the adapter drops pending projects; check the raw listing by hand)",
        by_name.contains_key("doomed")
    );

    // Repo-centric readers (Q4 left side; N1, N6, N8 printed).
    let universe = Universe {
        accounts: ids.values().cloned().collect(),
        restricted: ids.get("xavier").cloned().into_iter().collect(),
    };
    let mut bad = Vec::new();
    let mut readers: BTreeMap<RepoKey, BTreeSet<String>> = BTreeMap::new();
    let mut snaps = BTreeMap::new();
    for m in inv.values() {
        match block_on(host.sync_perms_repo(&id, &m.key.repo)) {
            Ok(s) => {
                let r: BTreeSet<String> = repo_readers(&s, &BTreeMap::new(), &universe)
                    .iter()
                    .map(|a| {
                        if a == ANONYMOUS {
                            a.clone()
                        } else {
                            name_of(a)
                        }
                    })
                    .collect();
                eprintln!(
                    "{}: complete={} lossy={:?} readers={r:?}",
                    m.repo_id, s.complete, s.lossy
                );
                readers.insert(m.key.clone(), r);
                snaps.insert(m.key.clone(), s);
            }
            Err(e) => bad.push(format!("{}: {e}", m.repo_id)),
        }
    }
    for row in expected
        .iter()
        .filter(|r| r.applies_to("gitlab") && r.r#ref == "*")
    {
        let Some(k) = by_name.get(&row.repo) else {
            bad.push(format!("{}: not listed", row.repo));
            continue;
        };
        let got: BTreeSet<String> = readers
            .get(k)
            .map(|r| {
                r.iter()
                    .filter(|a| USERS.contains(&a.as_str()) || *a == ANONYMOUS)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if got != row.readers {
            bad.push(format!(
                "{}: readers {got:?}, expected {:?}",
                row.repo, row.readers
            ));
        }
    }

    // User-centric (Q4 right side; N3, N11, N12 printed).
    let internal: BTreeSet<RepoKey> = inv
        .values()
        .filter(|m| m.visibility == Visibility::Internal && !m.disabled)
        .filter(|m| {
            snaps
                .get(&m.key)
                .is_some_and(|s: &lanternfish_scm::model::PermSnapshot| {
                    s.grants
                        .iter()
                        .any(|g| g.subject == Subject::NonExternalAuthenticated)
                })
        })
        .map(|m| m.key.clone())
        .collect();
    let known_repo = |r: &lanternfish_scm::model::HostRepoId| {
        inv.values()
            .find(|m| &m.key.repo == r)
            .map_or(KnownRepo::Unknown, |m| {
                if m.disabled {
                    KnownRepo::Disabled
                } else {
                    KnownRepo::Indexed
                }
            })
    };
    // From 19.6 the user round grants an internal members-only project's
    // non-external Guests, and nothing marks the repo (R9).
    let guests_on = lanternfish_scm::hosts::gitlab::guests_verified(
        block_on(host.version(&iid)).expect("version"),
    );
    // What each user's own round grants (Sudo listings at T and, from
    // 19.6, at Guest; plus the internal path and public repos).
    let mut user_side: BTreeMap<String, BTreeSet<RepoKey>> = BTreeMap::new();
    for (name, uid) in &ids {
        let h = UserCredHandle {
            identity: iid.clone(),
            account: HostAccount {
                host: host_id.clone(),
                account: uid.clone(),
            },
        };
        let t0 = std::time::Instant::now();
        match block_on(host.sync_user(&h, UnixMillis::now(), UnixMillis(0), &known_repo)) {
            Ok(UserOutcome::Synced { snapshot, status }) => {
                let at: BTreeMap<RepoKey, lanternfish_scm::model::UnixMillis> = internal
                    .iter()
                    .map(|k| (k.clone(), snapshot.as_of))
                    .collect();
                let x = expand_internal(&snapshot, &status, &at);
                let mut got: BTreeSet<RepoKey> =
                    x.grants.iter().map(|g| g.unit.repo().clone()).collect();
                got.extend(
                    snaps
                        .iter()
                        .filter(|(_, s)| s.grants.iter().any(|g| g.subject == Subject::Anonymous))
                        .map(|(k, _)| k.clone()),
                );
                let want: BTreeSet<RepoKey> = readers
                    .iter()
                    .filter(|(_, r)| r.contains(name))
                    .map(|(k, _)| k.clone())
                    .collect();
                eprintln!(
                    "user {name}: status {status:?} complete={} lossy={:?} in {:?}",
                    snapshot.complete,
                    snapshot.lossy,
                    t0.elapsed()
                );
                // A plain member's listing is complete: in particular a
                // project pending deletion (carol is a member of `doomed`)
                // is not an unknown project.
                if USERS.contains(&name.as_str()) && !snapshot.complete {
                    bad.push(format!("user {name}: incomplete {:?}", snapshot.lossy));
                }
                // F7: from 19.6 an internal members-only project's
                // non-external Guests are granted by the user round only.
                // Whether such a grant is right is judged below by GitLab's
                // own tree under Sudo (a grant it refuses is a LEAK), not by
                // the adapter's reading of `external`. Any other difference
                // is a mismatch.
                let extra: BTreeSet<&RepoKey> = got
                    .difference(&want)
                    .filter(|k| {
                        !(guests_on
                            && inv.get(*k).is_some_and(|m| {
                                m.repository_access_private
                                    && m.guest_audience == GuestAudience::NonExternal
                            }))
                    })
                    .collect();
                if USERS.contains(&name.as_str()) && (!extra.is_empty() || !want.is_subset(&got)) {
                    bad.push(format!(
                        "user {name}: user-centric {got:?}, repo-centric {want:?}"
                    ));
                }
                user_side.insert(name.clone(), got);
            }
            Ok(UserOutcome::Skipped { status, detail }) => {
                eprintln!("user {name}: skipped ({status:?}): {detail}")
            }
            Err(e) => eprintln!("user {name}: error {e}"),
        }
    }
    // GitLab itself as the oracle: the repository tree under Sudo, for
    // every active non-administrator account and every listed project
    // (`git ls-remote` with the users' own passwords agreed on the stand).
    // Granted = the repo-side readers or the user's own round. A grant
    // GitLab refuses is a leak and always fails; from 19.6 (F7, D45.1) a
    // read GitLab allows that lanternfish does not grant fails too. Below
    // 19.6 a withheld read must be disclosed (`gitlab_members_only_low_role`).
    let secret = std::fs::read_to_string(&tok).expect("token");
    let secret = secret.trim();
    let tree = |pid: &str, uid: &str| -> u16 {
        let mut r = Request::get(format!("/api/v4/projects/{pid}/repository/tree"));
        r.headers
            .push(("PRIVATE-TOKEN".into(), HeaderValue::sensitive(secret)));
        r.headers.push(("Sudo".into(), HeaderValue::sensitive(uid)));
        block_on(transport.send(r)).expect("tree").status
    };
    let guests = lanternfish_scm::hosts::gitlab::guests_verified(
        block_on(host.version(&iid)).expect("version"),
    );
    let mut withheld = Vec::new();
    let mut cells = Vec::new();
    for name in USERS.iter().copied().chain(["xavier"]) {
        let Some(uid) = ids.get(name) else {
            bad.push(format!("{name}: no account id"));
            continue;
        };
        for m in inv.values() {
            let allowed = match tree(m.key.repo.as_str(), uid) {
                200 => true,
                403 | 404 => false,
                s => {
                    bad.push(format!("{} as {name}: tree answered {s}", m.repo_id));
                    continue;
                }
            };
            let repo_side = readers.get(&m.key).is_some_and(|r| r.contains(name));
            let user = user_side.get(name).is_some_and(|g| g.contains(&m.key));
            let granted = repo_side || user;
            let disclosed = snaps.get(&m.key).is_some_and(|s| {
                s.lossy
                    .contains(&LossReason::Other(loss::MEMBERS_ONLY_LOW_ROLE.into()))
            });
            if m.repository_access_private || m.disabled {
                cells.push(format!(
                    "{:<24} {name:<7} gitlab={} granted={} (repo-side {repo_side}, user-side {user})",
                    m.repo_id,
                    if allowed { "reads" } else { "no" },
                    granted
                ));
            }
            match (allowed, granted) {
                (false, true) => bad.push(format!("LEAK {} granted to {name}", m.repo_id)),
                (true, false) if disclosed && !guests => {
                    withheld.push(format!("{}:{name}", m.repo_id))
                }
                (true, false) => bad.push(format!("{}: {name} reads, not granted", m.repo_id)),
                _ => {}
            }
        }
    }
    eprintln!(
        "oracle, members-only and disabled cells:\n  {}",
        cells.join("\n  ")
    );
    eprintln!("oracle: withheld and disclosed (below 19.6 only): {withheld:?}");
    if guests && !withheld.is_empty() {
        bad.push(format!("withheld on 19.6: {withheld:?}"));
    }

    // Merge-request heads (GL§6.2): monorepo has one from its own `dev`
    // and one from a fork (`seed.sh`).
    if let Some(mono) = by_name.get("monorepo") {
        let prs = block_on(host.list_prs(&id, &mono.repo, None)).expect("list_prs");
        let heads: BTreeSet<(String, bool)> = prs
            .items
            .iter()
            .map(|p| (p.source_ref.clone(), p.same_repo))
            .collect();
        eprintln!("monorepo merge requests: {heads:?}");
        let want = BTreeSet::from([
            ("refs/heads/dev".to_string(), true),
            ("refs/heads/release/1.0".to_string(), false),
        ]);
        if heads != want {
            bad.push(format!("merge requests {heads:?}, expected {want:?}"));
        }
    } else {
        bad.push("monorepo: not listed".into());
    }

    eprintln!(
        "GL§15: Q4 = {}; Q5, Q9, Q11, Q12, N4-N7, N10 need the e2e run or manual probes (see docs/status/scm-gitlab.md)",
        if bad.is_empty() {
            "members/all and Sudo listings agree on the stand"
        } else {
            "DISAGREE"
        }
    );
    assert!(bad.is_empty(), "stand disagrees:\n{}", bad.join("\n"));
}

/// Opt-in live check of system hooks (GL§8), skipped unless all are set:
///
/// - `LANTERNFISH_STAND_GITLAB_URL` as above;
/// - `LANTERNFISH_STAND_GITLAB_HOOK_TOKEN`: path (0600) of an
///   administrator token with the `api` scope (`read_api` cannot manage
///   hooks: 403 `insufficient_scope`, seen on 19.6.2);
/// - `LANTERNFISH_STAND_GITLAB_HOOK_KEY`: path (0600) of the `whsec_`
///   signing token;
/// - `LANTERNFISH_STAND_GITLAB_HOOK_URL`: the receiver URL as GitLab
///   reaches it (e.g. `http://host.docker.internal:18999/hook`);
/// - `LANTERNFISH_STAND_GITLAB_HOOK_DIR`: deliveries a recorder there wrote,
///   one JSON file each (`{"headers": {...}, "body": "..."}`).
///
/// It registers (or re-registers) the hook through `subscribe`, reads
/// `subscription_health`, then passes every recorded delivery through the
/// receiver's Standard Webhooks check and `parse_hint`. Nothing in it is
/// committed: the key and tokens exist only for the run.
#[test]
fn live_gitlab_system_hooks() {
    let vars = [
        URL,
        "LANTERNFISH_STAND_GITLAB_HOOK_TOKEN",
        "LANTERNFISH_STAND_GITLAB_HOOK_KEY",
        "LANTERNFISH_STAND_GITLAB_HOOK_URL",
        "LANTERNFISH_STAND_GITLAB_HOOK_DIR",
    ];
    let Ok(v) = vars
        .iter()
        .map(std::env::var)
        .collect::<Result<Vec<String>, _>>()
    else {
        eprintln!("skipped: set {vars:?} to run the live GitLab hook test");
        return;
    };
    use lanternfish_scm::host::{Hint, ReceiverTarget, SubHealth, SubScope};
    use lanternfish_scm::receiver::{Limits, Reject, SubEntry, receive_at};
    let origin = origin_of(&v[0]).expect("stand URL");
    assert!(
        loopback(&origin),
        "refusing non-loopback stand URL {origin}"
    );
    let admin = token_file(&v[1]);
    let key = token_file(&v[2]);
    let transport =
        Arc::new(UreqTransport::new(&origin, Duration::from_secs(60), 16 << 20).unwrap());
    let iid = IdentityId("hooks".into());
    let host_id = HostId::new("gitlab").unwrap();
    let host = GitLabHost::new(
        host_id.clone(),
        transport,
        BTreeMap::from([(
            iid.clone(),
            GitLabIdentity {
                secret: SecretRef::File(admin),
                kind: CredKind::Pat,
                scopes: vec!["api".into(), "sudo".into()],
            },
        )]),
        GitLabConfig::default(),
    )
    .unwrap();
    let id = Identity {
        id: iid,
        host: host_id.clone(),
    };
    let target = ReceiverTarget {
        url: v[3].clone(),
        secret: Some(SecretRef::File(key.clone())),
    };
    let sub = block_on(host.subscribe(&id, &SubScope::System, &target)).expect("subscribe");
    eprintln!("subscribe: {sub:?}");
    let health = block_on(host.subscription_health(&id, &sub)).expect("health");
    eprintln!("subscription_health: {health:?}");
    assert_eq!(health, SubHealth::Healthy);
    // Registering again updates the same hook (no duplicate).
    let again = block_on(host.subscribe(&id, &SubScope::System, &target)).expect("subscribe again");
    assert_eq!(again.host_sub_id, sub.host_sub_id);

    let secret = SecretRef::File(key).resolve().unwrap();
    let entry = SubEntry {
        id: sub.id.clone(),
        host: host_id.clone(),
        verifier: lanternfish_scm::hosts::gitlab::verifier(secret),
    };
    let mut files: Vec<_> = std::fs::read_dir(&v[4])
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no recorded deliveries in {}", v[4]);
    let mut events = BTreeSet::new();
    for f in files {
        let rec: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
        let headers: Vec<(String, String)> = rec["headers"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string()))
            .collect();
        let body = rec["body"].as_str().unwrap().as_bytes().to_vec();
        let ts: u64 = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("webhook-timestamp"))
            .and_then(|(_, v)| v.parse().ok())
            .expect("webhook-timestamp");
        let now = std::time::UNIX_EPOCH + Duration::from_secs(ts + 5);
        let o = receive_at(
            &host_id,
            Some(&entry),
            &headers,
            &body[..],
            Limits::default(),
            now,
        );
        let d = o
            .delivery
            .unwrap_or_else(|r| panic!("{}: rejected {r:?}", f.display()));
        let hints = host.parse_hint(&d);
        let event: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let name = event["event_name"]
            .as_str()
            .or(event["object_kind"].as_str())
            .unwrap_or("?")
            .to_string();
        eprintln!("{}: {name} -> {hints:?}", f.display());
        // Events the adapter documents as yielding no hint (`HookStats.ignored`).
        let no_hint = ["user_create", "group_create", "key_create", "key_destroy"];
        assert!(
            !hints.iter().any(|h| matches!(h, Hint::Unparsed { .. }))
                && (no_hint.contains(&name.as_str()) || !hints.is_empty()),
            "{name}: {hints:?}"
        );
        events.insert(name);
        // One flipped body byte is refused.
        let mut forged = body.clone();
        forged[0] ^= 1;
        let o = receive_at(
            &host_id,
            Some(&entry),
            &headers,
            &forged[..],
            Limits::default(),
            now,
        );
        assert_eq!(o.delivery.unwrap_err(), Reject::BadSignature);
    }
    eprintln!("verified events: {events:?}");
}

/// `per_page` for the contract test: `LANTERNFISH_STAND_PAGE_SIZE`, else
/// the adapter's default (100).
fn page_size() -> u32 {
    std::env::var("LANTERNFISH_STAND_PAGE_SIZE")
        .ok()
        .map(|v| v.parse().expect("LANTERNFISH_STAND_PAGE_SIZE: 1..=100"))
        .unwrap_or(GitLabConfig::default().page_size)
}

/// The stand's sync host over the lfsync token, for the opt-in tests below.
fn sync_host() -> Option<(GitLabHost, Identity)> {
    let (Ok(url), Ok(tok)) = (std::env::var(URL), std::env::var(TOKEN)) else {
        return None;
    };
    let origin = origin_of(&url).expect("stand URL");
    assert!(
        loopback(&origin),
        "refusing non-loopback stand URL {origin}"
    );
    let transport =
        Arc::new(UreqTransport::new(&origin, Duration::from_secs(60), 16 << 20).unwrap());
    let iid = IdentityId("sync".into());
    let host_id = HostId::new("gitlab").unwrap();
    let host = GitLabHost::new(
        host_id.clone(),
        transport,
        BTreeMap::from([(
            iid.clone(),
            GitLabIdentity {
                secret: SecretRef::File(token_file(&tok)),
                kind: CredKind::Pat,
                scopes: SCOPES.iter().map(|s| s.to_string()).collect(),
            },
        )]),
        GitLabConfig::default(),
    )
    .unwrap();
    Some((
        host,
        Identity {
            id: iid,
            host: host_id,
        },
    ))
}

/// Admin Mode, live (N5, fixed in `12acd86`). Opt-in: the operator turns
/// Admin Mode on in the container first (`gitlab-rails runner
/// 'ApplicationSetting.current.update!(admin_mode: true)'`, then waits out
/// the settings cache, about a minute) and sets
/// `LANTERNFISH_STAND_ADMIN_MODE=1`. The lfsync token has no `admin_mode`
/// scope: the self-check and the inventory must fail closed as a
/// credential failure, never answer a shortened listing.
#[test]
fn live_gitlab_admin_mode() {
    if std::env::var("LANTERNFISH_STAND_ADMIN_MODE").as_deref() != Ok("1") {
        eprintln!("skipped: set LANTERNFISH_STAND_ADMIN_MODE=1 (Admin Mode on) to run");
        return;
    }
    let (host, id) = sync_host().expect("set the stand URL and token");
    let check = block_on(host.self_check(&id.id));
    eprintln!("self_check: {check:?}");
    assert!(
        matches!(check, Err(HostError::CredentialFailure { .. })),
        "self_check under Admin Mode: {check:?}"
    );
    let listing = block_on(host.list_repos(&id, None));
    assert!(
        matches!(listing, Err(HostError::CredentialFailure { .. })),
        "inventory under Admin Mode must fail closed, got {:?}",
        listing.map(|p| p.items.len())
    );
}

/// Rate-limit classification through the adapter (F19). Opt-in: the
/// operator turns `throttle_authenticated_api` on with a small limit
/// (observed: 40 per 60 s) and sets `LANTERNFISH_STAND_THROTTLED=1`. The
/// adapter must classify GitLab's 429 as `Throttled` with its
/// `Retry-After`, within a bounded number of calls.
#[test]
fn live_gitlab_rate_limit() {
    if std::env::var("LANTERNFISH_STAND_THROTTLED").as_deref() != Ok("1") {
        eprintln!("skipped: set LANTERNFISH_STAND_THROTTLED=1 (throttle on) to run");
        return;
    }
    let (host, id) = sync_host().expect("set the stand URL and token");
    for n in 0..200 {
        match block_on(host.self_check(&id.id)) {
            Ok(_) => continue,
            Err(HostError::Throttled { retry_after, .. }) => {
                eprintln!("throttled after {n} self-checks, retry_after {retry_after:?}");
                assert!(retry_after.is_some(), "429 without Retry-After classified");
                return;
            }
            Err(e) => panic!("unexpected error under the throttle: {e}"),
        }
    }
    panic!("no 429 within 200 self-checks: is the throttle on?");
}
