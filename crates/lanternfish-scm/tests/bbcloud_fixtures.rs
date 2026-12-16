//! Bitbucket Cloud adapter core against recorded-response fixtures (no
//! network).
//!
//! `fixtures/bbcloud/stand.json` is synthesized by `fixtures/bbcloud/gen.py`;
//! it is **not a capture**. Every exchange carries a `provenance` tag:
//! `swagger` (shape documented by the v3 swagger [BC6]), `live-shape` (the
//! shape of a live anonymous page [BCX1], values synthetic) or `inferred`
//! (undocumented: access-token 401 on `/2.0/user`, `CHANGE-####` bodies,
//! rate-limit header values, 429 without `Retry-After`). Tests that edit an
//! exchange inline say which kind they model.

mod common;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::block_on;
use lanternfish_scm::cred::{CredKind, CredentialRecord, IdentityRole, SecretRef};
use lanternfish_scm::error::{BucketId, ErrorClass, HostError};
use lanternfish_scm::host::{BoxFut, CodeHost, Identity};
use lanternfish_scm::hosts::bbcloud::{
    APP_PASSWORD_REMOVED, BbcConfig, BbcCred, BbcHost, BbcIdentity, BbcRole, MoveKind, OAuthGrant,
};
use lanternfish_scm::http::{
    Method, ReplayKey, ReplayTransport, Request, Response, Transport, TransportError,
};
use lanternfish_scm::model::{
    HostId, HostRepoId, IdentityId, RepoEvent, RepoKey, RepoMeta, UnixMillis, Visibility,
};

const API: &str = "https://api.bbc.example.test";
const GIT: &str = "https://bbc.example.test";
const LABELS: [&str; 5] = ["inv", "perms", "hooks", "alice", "bob"];

fn stand() -> serde_json::Value {
    serde_json::from_str(include_str!("fixtures/bbcloud/stand.json")).unwrap()
}

fn uuid_of(kind: &str, name: &str) -> String {
    stand()[kind][name].as_str().unwrap().to_string()
}

fn enc(u: &str) -> String {
    u.replace('{', "%7B").replace('}', "%7D")
}

/// The fixture as a strict replay transport. Requests are matched on their
/// `Authorization` value through `label_auth`, so an answer recorded for
/// one identity can never serve another.
fn replay() -> ReplayTransport {
    let v = stand();
    assert_eq!(v["origin"], API);
    let mut t = ReplayTransport::new(API);
    for e in v["exchanges"].as_array().unwrap() {
        assert!(
            ["swagger", "live-shape", "inferred"].contains(&e["provenance"].as_str().unwrap()),
            "every exchange states its provenance"
        );
        let headers = e["headers"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.as_str().unwrap().to_string()))
            .collect();
        t.add(
            ReplayKey {
                method: match e["method"].as_str().unwrap() {
                    "GET" => Method::Get,
                    "POST" => Method::Post,
                    m => panic!("method {m}"),
                },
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
    for l in LABELS {
        t.label_auth(&format!("Bearer {l}-token"), l);
    }
    t
}

/// A transport whose replay can be swapped between calls (a second
/// listing with different answers, on the same host instance), or in the
/// middle of one listing ([`Swap::after`]).
#[derive(Debug)]
struct Swap {
    cur: Mutex<Arc<ReplayTransport>>,
    /// Once a request for this path and query is answered, the host's
    /// state changes to this replay (R111: a change between two pages).
    then: Mutex<Option<(String, Arc<ReplayTransport>)>>,
}

impl Swap {
    fn new(t: ReplayTransport) -> Self {
        Self {
            cur: Mutex::new(Arc::new(t)),
            then: Mutex::new(None),
        }
    }
    fn set(&self, t: ReplayTransport) -> Arc<ReplayTransport> {
        let t = Arc::new(t);
        *self.cur.lock().unwrap() = t.clone();
        t
    }
    fn current(&self) -> Arc<ReplayTransport> {
        self.cur.lock().unwrap().clone()
    }
    /// After the request for `path` is answered, answer from `t`.
    fn after(&self, path: &str, t: ReplayTransport) -> Arc<ReplayTransport> {
        let t = Arc::new(t);
        *self.then.lock().unwrap() = Some((path.to_string(), t.clone()));
        t
    }
}

impl Transport for Swap {
    fn origin(&self) -> &str {
        API
    }
    fn send<'a>(&'a self, req: Request) -> BoxFut<'a, Result<Response, TransportError>> {
        let t = self.current();
        let next = {
            let mut g = self.then.lock().unwrap();
            if g.as_ref().is_some_and(|(p, _)| *p == req.path_and_query) {
                g.take().map(|(_, n)| n)
            } else {
                None
            }
        };
        Box::pin(async move {
            let r = t.send(req).await;
            if let Some(n) = next {
                *self.cur.lock().unwrap() = n;
            }
            r
        })
    }
}

fn key(label: &str, path: &str) -> ReplayKey {
    ReplayKey {
        method: Method::Get,
        path_and_query: path.into(),
        sudo: Some(label.into()),
    }
}

fn json(code: u16, v: serde_json::Value) -> Response {
    Response {
        status: code,
        headers: vec![],
        body: serde_json::to_vec(&v).unwrap(),
    }
}

struct Fx {
    _dir: tempfile::TempDir,
    swap: Arc<Swap>,
    host: BbcHost,
    inv: Identity,
    perms: Identity,
    hooks: Identity,
    secrets: BTreeMap<String, SecretRef>,
    host_id: HostId,
}

fn cfg() -> BbcConfig {
    BbcConfig {
        workspaces: vec!["acme".into(), "beta".into()],
        git_base: GIT.into(),
        page_len: 2,
        pr_page_len: 2,
        max_pages: 20,
        ..BbcConfig::default()
    }
}

fn fx_with(t: ReplayTransport, cfg: BbcConfig) -> Fx {
    fx_build(t, cfg, BbcCred::AccessToken)
}

/// `fx_with` with the inventory identity's credential kind chosen.
fn fx_build(t: ReplayTransport, cfg: BbcConfig, inv_cred: BbcCred) -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let swap = Arc::new(Swap::new(t));
    let host_id = HostId::new("bbc").unwrap();
    let mut ids = BTreeMap::new();
    let mut secrets = BTreeMap::new();
    for (label, cred, role) in [
        ("inv", inv_cred, BbcRole::Inventory),
        ("perms", BbcCred::ApiToken, BbcRole::Perms),
        ("hooks", BbcCred::ApiToken, BbcRole::Hooks),
    ] {
        let p = dir.path().join(label);
        std::fs::write(&p, format!("{label}-token\n")).unwrap();
        std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        let secret = SecretRef::File(p);
        secrets.insert(label.to_string(), secret.clone());
        ids.insert(
            IdentityId(label.into()),
            BbcIdentity {
                secret,
                cred,
                roles: [role].into(),
                account_uuid: None,
            },
        );
    }
    // Delegated users: each one's own authorization-code OAuth token,
    // bound to their account uuid (§21.2, §21.5).
    for label in ["alice", "bob"] {
        let p = dir.path().join(label);
        std::fs::write(&p, format!("{label}-token\n")).unwrap();
        std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        let secret = SecretRef::File(p);
        secrets.insert(label.to_string(), secret.clone());
        ids.insert(
            IdentityId(format!("user-{label}")),
            BbcIdentity {
                secret,
                cred: BbcCred::OAuth(OAuthGrant::AuthorizationCode),
                roles: [BbcRole::User].into(),
                account_uuid: Some(uuid_of("accounts", label)),
            },
        );
    }
    let host = BbcHost::new(host_id.clone(), swap.clone(), ids, cfg).unwrap();
    let ident = |l: &str| Identity {
        id: IdentityId(l.into()),
        host: host_id.clone(),
    };
    Fx {
        _dir: dir,
        swap,
        inv: ident("inv"),
        perms: ident("perms"),
        hooks: ident("hooks"),
        host,
        secrets,
        host_id,
    }
}

fn fx() -> Fx {
    fx_with(replay(), cfg())
}

fn class<T: std::fmt::Debug>(r: Result<T, HostError>) -> ErrorClass {
    r.expect_err("expected an error").class()
}

fn list(f: &Fx) -> Result<Vec<RepoMeta>, HostError> {
    let mut out = Vec::new();
    let mut page = None;
    loop {
        let p = block_on(f.host.list_repos(&f.inv, page))?;
        out.extend(p.items);
        match p.next {
            Some(n) => page = Some(n),
            None => return Ok(out),
        }
    }
}

fn hid(name: &str) -> HostRepoId {
    HostRepoId::new(uuid_of("repos", name)).unwrap()
}

/// Tokens travel only in the Authorization header, as Bearer, and every
/// request matched a recorded exchange.
fn assert_clean(t: &ReplayTransport) {
    assert!(t.misses().is_empty(), "unmatched: {:?}", t.misses());
    for r in t.log() {
        assert!(!r.path_and_query.contains("token"), "{}", r.path_and_query);
        let auth = r.header("Authorization").expect("authorized").expose();
        assert!(auth.starts_with("Bearer "), "REST is Bearer only");
    }
}

fn acme_page(page: u64, rows: serde_json::Value, size: u64, next: Option<u64>) -> Response {
    let ws = uuid_of("workspaces", "acme");
    let mut body = serde_json::json!({
        "pagelen": 2, "size": size, "page": page, "values": rows,
    });
    if let Some(n) = next {
        body["next"] =
            format!("{API}/2.0/repositories/{ws}?pagelen=2&sort=created_on&page={n}").into();
    }
    json(200, body)
}

fn acme_path(page: u64) -> String {
    format!(
        "/2.0/repositories/{}?pagelen=2&sort=created_on&page={page}",
        enc(&uuid_of("workspaces", "acme"))
    )
}

/// The recorded rows of one fixture page.
fn rows_of(path: &str) -> Vec<serde_json::Value> {
    stand()["exchanges"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"] == path && e["sudo"] == "inv")
        .unwrap()["body"]["values"]
        .as_array()
        .unwrap()
        .clone()
}

#[test]
fn inventory_lists_every_configured_workspace() {
    let f = fx();
    let repos = list(&f).unwrap();
    let by: BTreeMap<String, &RepoMeta> = repos
        .iter()
        .map(|m| (m.repo_id.rsplit('/').next().unwrap().to_string(), m))
        .collect();
    assert_eq!(
        by.keys().cloned().collect::<Vec<_>>(),
        ["app", "lib", "site", "tools"]
    );
    let app = by["app"];
    assert_eq!(
        app.key,
        RepoKey::new(HostId::new("bbc").unwrap(), hid("app"))
    );
    assert_eq!(app.repo_id, "bbc/acme/app");
    // Built from validated slugs; `links.clone` (evil.example.test) is
    // never used (S7).
    assert_eq!(app.clone_url, format!("{GIT}/acme/app.git"));
    assert_eq!(app.visibility, Visibility::Private);
    assert_eq!(by["lib"].visibility, Visibility::Public);
    assert!(!app.archived && !app.disabled);
    // HEAD from ls-remote decides the default branch (head authoritative).
    assert_eq!(app.default_branch, None);
    assert!(f.host.head_is_authoritative(app));
    assert_eq!(
        by["tools"].fork_of,
        Some(RepoKey::new(HostId::new("bbc").unwrap(), hid("app")))
    );
    // `site` has no `workspace` field: the full_name fallback places it.
    assert_eq!(by["site"].repo_id, "bbc/beta/site");
    assert!(app.updated_at.is_some());
    let t = f.swap.current();
    assert_clean(&t);
    // Paths name workspaces by uuid, never by slug, after resolution.
    assert!(
        t.log()
            .iter()
            .filter(|r| r.path_and_query.starts_with("/2.0/repositories/"))
            .all(|r| r.path_and_query.contains("%7B"))
    );
    // Pinned uuids are reported for the store.
    assert_eq!(
        f.host.workspace_uuids(),
        vec![
            ("acme".into(), Some(uuid_of("workspaces", "acme"))),
            ("beta".into(), Some(uuid_of("workspaces", "beta"))),
        ]
    );
    // An identical second listing reports no move, and the same metas.
    assert_eq!(list(&f).unwrap(), repos);
    assert!(f.host.take_moves().is_empty());
    // git remote: only for this host's workspace/slug URLs.
    assert_eq!(f.host.git_remote(app, &f.inv).unwrap().url, app.clone_url);
    let mut evil = app.clone();
    evil.clone_url = "https://evil.example.test/acme/app.git".into();
    assert!(f.host.git_remote(&evil, &f.inv).is_err());
    evil.clone_url = format!("{GIT}/other/app.git");
    assert!(f.host.git_remote(&evil, &f.inv).is_err());
}

#[test]
fn listing_needs_the_inventory_role() {
    let f = fx();
    assert_eq!(
        class(block_on(f.host.list_repos(&f.perms, None))),
        ErrorClass::CredentialFailure
    );
    assert_eq!(
        class(block_on(f.host.list_prs(&f.hooks, &hid("app"), None))),
        ErrorClass::CredentialFailure
    );
    assert!(f.swap.current().log().is_empty(), "nothing was sent");
}

/// Project and workspace moves are not `RepoMeta` fields: the adapter
/// reports them (§21.3).
#[test]
fn project_and_workspace_moves_are_reported() {
    let f = fx();
    list(&f).unwrap();
    // `app` moves to project P2; `tools` moves to workspace beta.
    let mut t = replay();
    let mut p1 = rows_of(&acme_path(1));
    p1[0]["project"]["uuid"] = uuid_of("projects", "P2").into();
    let lib = p1[1].clone();
    t.add(
        key("inv", &acme_path(1)),
        acme_page(1, serde_json::json!([p1[0], lib]), 2, None),
    );
    let beta_path = format!(
        "/2.0/repositories/{}?pagelen=2&sort=created_on&page=1",
        enc(&uuid_of("workspaces", "beta"))
    );
    let mut beta = rows_of(&beta_path);
    let mut tools = rows_of(&acme_path(2))[0].clone();
    tools["workspace"]["uuid"] = uuid_of("workspaces", "beta").into();
    tools["workspace"]["slug"] = "beta".into();
    tools["full_name"] = "beta/tools".into();
    beta.push(tools);
    t.add(
        key("inv", &beta_path),
        json(
            200,
            serde_json::json!({"pagelen": 2, "size": 2, "page": 1, "values": beta}),
        ),
    );
    f.swap.set(t);
    let repos = list(&f).unwrap();
    assert!(repos.iter().any(|m| m.repo_id == "bbc/beta/tools"));
    let moves = f.host.take_moves();
    assert_eq!(moves.len(), 2, "{moves:?}");
    let project = moves.iter().find(|m| m.kind == MoveKind::Project).unwrap();
    assert!(matches!(
        &project.event,
        RepoEvent::Transferred { repo, from, to }
            if repo.repo == hid("app")
                && *from == format!("project:{}", uuid_of("projects", "P1"))
                && *to == format!("project:{}", uuid_of("projects", "P2"))
    ));
    let ws = moves
        .iter()
        .find(|m| m.kind == MoveKind::Workspace)
        .unwrap();
    assert!(matches!(
        &ws.event,
        RepoEvent::Transferred { repo, from, to }
            if repo.repo == hid("tools") && from == "acme" && to == "beta"
    ));
    assert!(f.host.take_moves().is_empty(), "drained");
}

#[test]
fn get_repo_and_gone_paths() {
    let f = fx();
    // Unknown location before any listing: Transient, never gone.
    assert_eq!(
        class(block_on(f.host.get_repo(&f.inv, &hid("app")))),
        ErrorClass::Transient
    );
    list(&f).unwrap();
    let m = block_on(f.host.get_repo(&f.inv, &hid("app"))).unwrap();
    assert_eq!(m.repo_id, "bbc/acme/app");
    // 404 for a known uuid: unconfirmed gone (confirmation needs the
    // listing and the guard, §3.1).
    assert_eq!(
        class(block_on(f.host.get_repo(&f.inv, &hid("lib")))),
        ErrorClass::ResourceGoneUnconfirmed
    );
    let app_path = format!(
        "/2.0/repositories/{}/{}",
        enc(&uuid_of("workspaces", "acme")),
        enc(&uuid_of("repos", "app"))
    );
    let row = rows_of(&acme_path(1))[0].clone();
    // Another repo answered at our uuid's path: unconfirmed gone.
    let mut other = row.clone();
    other["uuid"] = uuid_of("repos", "site").into();
    let mut t = replay();
    t.add(key("inv", &app_path), json(200, other));
    f.swap.set(t);
    assert_eq!(
        class(block_on(f.host.get_repo(&f.inv, &hid("app")))),
        ErrorClass::ResourceGoneUnconfirmed
    );
    // Transferred to an unconfigured workspace: left scope, suspended.
    let mut moved = row.clone();
    moved["workspace"]["uuid"] = "{f0000000-0000-4000-8000-00000000000f}".into();
    let mut t = replay();
    t.add(key("inv", &app_path), json(200, moved));
    f.swap.set(t);
    assert_eq!(
        class(block_on(f.host.get_repo(&f.inv, &hid("app")))),
        ErrorClass::ResourceGoneUnconfirmed
    );
    // Transferred to the other configured workspace: a workspace move.
    let mut moved = row;
    moved["workspace"]["uuid"] = uuid_of("workspaces", "beta").into();
    moved["workspace"]["slug"] = "beta".into();
    moved["full_name"] = "beta/app".into();
    let mut t = replay();
    t.add(key("inv", &app_path), json(200, moved));
    f.swap.set(t);
    let m = block_on(f.host.get_repo(&f.inv, &hid("app"))).unwrap();
    assert_eq!(m.repo_id, "bbc/beta/app");
    assert!(
        f.host
            .take_moves()
            .iter()
            .any(|m| m.kind == MoveKind::Workspace)
    );
    // A 410 on a repo is a platform retirement, never "gone".
    let mut t = replay();
    t.add(
        key(
            "inv",
            &app_path.replace(
                &enc(&uuid_of("workspaces", "acme")),
                &enc(&uuid_of("workspaces", "beta")),
            ),
        ),
        json(
            410,
            serde_json::json!({"type": "error", "error": {"message": "Gone"}}),
        ),
    );
    f.swap.set(t);
    assert_eq!(
        class(block_on(f.host.get_repo(&f.inv, &hid("app")))),
        ErrorClass::PlatformRetired
    );
}

#[test]
fn open_prs_with_same_repo_sources() {
    let f = fx();
    list(&f).unwrap();
    let prs = block_on(f.host.list_prs(&f.inv, &hid("app"), None))
        .unwrap()
        .items;
    let got: Vec<(String, String, bool)> = prs
        .iter()
        .map(|p| (p.id.clone(), p.source_ref.clone(), p.same_repo))
        .collect();
    assert_eq!(
        got,
        vec![
            ("1".into(), "refs/heads/feature/x".into(), true),
            // From the fork `tools`: never a source.
            ("2".into(), "refs/heads/fix".into(), false),
            ("3".into(), "refs/heads/topic/y".into(), true),
        ]
    );
    assert_clean(&f.swap.current());
    // A PR targeting another repo, or with an unreadable branch, fails the
    // listing (PrSources unknown), never a shorter one.
    let pbase = format!(
        "/2.0/repositories/{}/{}/pullrequests?state=OPEN&pagelen=2&page=2",
        enc(&uuid_of("workspaces", "acme")),
        enc(&uuid_of("repos", "app"))
    );
    let pr3 = |dest: &str, branch: &str| {
        serde_json::json!({"pagelen": 2, "size": 3, "page": 2, "values": [{
            "id": 3, "state": "OPEN",
            "source": {"repository": {"uuid": uuid_of("repos", "app")}, "branch": {"name": branch}},
            "destination": {"repository": {"uuid": uuid_of("repos", dest)}, "branch": {"name": "main"}},
        }]})
    };
    for (dest, branch) in [("lib", "topic/y"), ("app", "bad..name"), ("app", "")] {
        let mut t = replay();
        t.add(key("inv", &pbase), json(200, pr3(dest, branch)));
        f.swap.set(t);
        assert_eq!(
            class(block_on(f.host.list_prs(&f.inv, &hid("app"), None))),
            ErrorClass::Protocol,
            "{dest} {branch}"
        );
    }
}

/// Every paging anomaly fails the listing; none yields a shorter one.
#[test]
fn paging_guard_never_returns_less() {
    let p1 = rows_of(&acme_path(1));
    let p2 = rows_of(&acme_path(2));
    let ws = uuid_of("workspaces", "acme");
    type Edit = Box<dyn Fn(&mut ReplayTransport)>;
    let cases: Vec<(&str, Edit, ErrorClass)> = vec![
        (
            // A delete between pages: offset paging skips a row.
            "size changes between pages",
            Box::new(move |t| {
                t.add(
                    key("inv", &acme_path(2)),
                    acme_page(2, serde_json::json!([]), 2, None),
                )
            }),
            ErrorClass::Transient,
        ),
        (
            "rows counted differ from size",
            Box::new(|t| {
                t.add(
                    key("inv", &acme_path(2)),
                    acme_page(2, serde_json::json!([]), 3, None),
                )
            }),
            ErrorClass::Transient,
        ),
        (
            "next link off-origin",
            {
                let p1 = p1.clone();
                let ws = ws.clone();
                Box::new(move |t| {
                    let mut r = acme_page(1, serde_json::json!(p1), 3, None);
                    let mut b: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
                    b["next"] = format!(
                        "https://evil.example.test/2.0/repositories/{ws}?pagelen=2&sort=created_on&page=2"
                    )
                    .into();
                    r.body = serde_json::to_vec(&b).unwrap();
                    t.add(key("inv", &acme_path(1)), r)
                })
            },
            ErrorClass::Protocol,
        ),
        (
            "empty page that is not the last",
            Box::new(|t| {
                t.add(
                    key("inv", &acme_path(1)),
                    acme_page(1, serde_json::json!([]), 3, Some(2)),
                )
            }),
            ErrorClass::Protocol,
        ),
        (
            "echoed page differs",
            {
                let p1 = p1.clone();
                Box::new(move |t| {
                    t.add(
                        key("inv", &acme_path(1)),
                        acme_page(3, serde_json::json!(p1), 3, Some(2)),
                    )
                })
            },
            ErrorClass::Protocol,
        ),
        (
            "more rows than asked",
            {
                let mut rows = p1.clone();
                rows.extend(p2.clone());
                Box::new(move |t| {
                    t.add(
                        key("inv", &acme_path(1)),
                        acme_page(1, serde_json::json!(rows), 3, None),
                    )
                })
            },
            ErrorClass::Protocol,
        ),
        (
            "row from another workspace",
            {
                let mut rows = p1.clone();
                rows[1]["workspace"]["uuid"] = uuid_of("workspaces", "beta").into();
                Box::new(move |t| {
                    t.add(
                        key("inv", &acme_path(1)),
                        acme_page(1, serde_json::json!(rows), 3, Some(2)),
                    )
                })
            },
            ErrorClass::Protocol,
        ),
        (
            "row without is_private",
            {
                let mut rows = p1.clone();
                rows[0].as_object_mut().unwrap().remove("is_private");
                Box::new(move |t| {
                    t.add(
                        key("inv", &acme_path(1)),
                        acme_page(1, serde_json::json!(rows), 3, Some(2)),
                    )
                })
            },
            ErrorClass::Protocol,
        ),
        (
            "bad slug",
            {
                let mut rows = p1.clone();
                rows[0]["slug"] = "../etc".into();
                Box::new(move |t| {
                    t.add(
                        key("inv", &acme_path(1)),
                        acme_page(1, serde_json::json!(rows), 3, Some(2)),
                    )
                })
            },
            ErrorClass::Protocol,
        ),
        (
            "uuid repeated with different content",
            {
                let mut row = p1[0].clone();
                row["is_private"] = false.into();
                Box::new(move |t| {
                    t.add(
                        key("inv", &acme_path(2)),
                        acme_page(2, serde_json::json!([row]), 3, None),
                    )
                })
            },
            // Any repeat is Transient: a row may be missing (R111 review M1).
            ErrorClass::Transient,
        ),
        (
            "workspace slug resolves to another slug",
            Box::new(|t| {
                t.add(
                    key("inv", "/2.0/workspaces/acme"),
                    json(
                        200,
                        serde_json::json!({"uuid": uuid_of("workspaces", "acme"), "slug": "other"}),
                    ),
                )
            }),
            ErrorClass::Protocol,
        ),
    ];
    for (name, edit, want) in cases {
        let mut t = replay();
        edit(&mut t);
        let f = fx_with(t, cfg());
        assert_eq!(class(list(&f)), want, "{name}");
        // Failed for the stated reason, not for an unrecorded request.
        assert!(f.swap.current().misses().is_empty(), "{name}");
    }
    // The page cap fails rather than truncates.
    let f = fx_with(
        replay(),
        BbcConfig {
            max_pages: 1,
            ..cfg()
        },
    );
    assert_eq!(class(list(&f)), ErrorClass::Protocol);
}

/// A workspace answering with another uuid than the pinned one was
/// recreated: it must be re-registered (§21.1).
#[test]
fn pinned_workspace_uuid_must_match() {
    let f = fx_with(
        replay(),
        BbcConfig {
            pinned: BTreeMap::from([(
                "acme".into(),
                "{a0000000-0000-4000-8000-0000000000ff}".into(),
            )]),
            ..cfg()
        },
    );
    // The pinned uuid is used as-is: its listing path has no exchange.
    assert!(list(&f).is_err());
    assert!(
        f.swap.current().misses()[0]
            .path_and_query
            .contains("0000000000ff")
    );
    // Pinned correctly: no workspace lookup for acme at all.
    let f = fx_with(
        replay(),
        BbcConfig {
            pinned: BTreeMap::from([("acme".into(), uuid_of("workspaces", "acme"))]),
            ..cfg()
        },
    );
    list(&f).unwrap();
    assert!(
        !f.swap
            .current()
            .log()
            .iter()
            .any(|r| r.path_and_query == "/2.0/workspaces/acme")
    );
}

/// Error taxonomy over the wire (§21.8).
#[test]
fn classification_over_the_wire() {
    let err = |status: u16, msg: &str| {
        json(
            status,
            serde_json::json!({"type": "error", "error": {"message": msg}}),
        )
    };
    // 410 on a listing: retirement, never a mass "gone".
    let mut t = replay();
    t.add(key("inv", &acme_path(1)), err(410, "Gone"));
    assert_eq!(class(list(&fx_with(t, cfg()))), ErrorClass::PlatformRetired);
    // A CHANGE code (inferred body shape) on any status.
    let mut t = replay();
    t.add(
        key("inv", &acme_path(1)),
        err(404, "CHANGE-2770: this API has been removed"),
    );
    match list(&fx_with(t, cfg())) {
        Err(HostError::PlatformRetired { code, .. }) => {
            assert_eq!(code.as_deref(), Some("CHANGE-2770"))
        }
        other => panic!("{other:?}"),
    }
    // A 401 talking about app passwords (inferred wording).
    let mut t = replay();
    t.add(
        key("inv", &acme_path(1)),
        err(401, "App passwords are no longer supported"),
    );
    match list(&fx_with(t, cfg())) {
        Err(HostError::CredentialFailure { detail, identity }) => {
            assert_eq!(detail, APP_PASSWORD_REMOVED);
            assert_eq!(identity.0, "inv");
        }
        other => panic!("{other:?}"),
    }
    // 429 without Retry-After (inferred: undocumented): throttled on the
    // inventory identity's own bucket, no delay of the host's choosing.
    let mut t = replay();
    let mut r = err(429, "Rate limit exceeded");
    r.headers.push(("retry-after".into(), "1".into()));
    t.add(key("inv", &acme_path(1)), r);
    let f = fx_with(t, cfg());
    assert_eq!(class(list(&f)), ErrorClass::Throttled);
    // R112 (audit A9): no headers, so the adapter's own backoff.
    assert_eq!(
        f.host.drain_throttle(),
        vec![(BucketId("rest:inv".into()), Some(Duration::from_secs(60)))]
    );
    // 5xx and connection-level failures are transient.
    let mut t = replay();
    t.add(key("inv", &acme_path(1)), err(503, "unavailable"));
    assert_eq!(class(list(&fx_with(t, cfg()))), ErrorClass::Transient);
}

/// `X-RateLimit-*` headers (values inferred, names from [BC9]) become
/// limit signals on the identity's own bucket.
#[test]
fn rate_limit_headers_are_learned() {
    let mut t = replay();
    let mut r = acme_page(1, serde_json::json!(rows_of(&acme_path(1))), 3, Some(2));
    r.headers = vec![
        ("x-ratelimit-limit".into(), "500".into()),
        ("x-ratelimit-nearlimit".into(), "true".into()),
        ("x-ratelimit-resource".into(), "api".into()),
    ];
    t.add(key("inv", &acme_path(1)), r);
    let f = fx_with(t, cfg());
    list(&f).unwrap();
    // Page 1 is answered twice: once read, once re-read after page 2
    // (R111, A6). Each answer's headers are learned.
    let s = f.host.drain_limit_signals();
    assert_eq!(s.len(), 2, "{s:?}");
    for s in &s {
        assert_eq!(s.bucket, BucketId("rest:inv".into()));
        assert_eq!(s.limit, Some(500.0));
        assert!(s.near_limit);
    }
    assert!(f.host.drain_limit_signals().is_empty());
}

fn record(f: &Fx, label: &str, kind: CredKind) -> CredentialRecord {
    CredentialRecord {
        id: IdentityId(label.into()),
        host: HostId::new("bbc").unwrap(),
        role: IdentityRole::Sync,
        principal: None,
        kind,
        secret: f.secrets[label].clone(),
        scopes: vec![],
        expires_at: Some(UnixMillis(UnixMillis::now().0 + 90 * 86_400_000)),
    }
}

#[test]
fn credential_validation_per_role() {
    let f = fx();
    // perms: whoami, admin on every workspace, permissions readable.
    let r = block_on(
        f.host
            .validate_credential(&record(&f, "perms", CredKind::ApiToken)),
    )
    .unwrap();
    assert!(r.accepted, "{r:?}");
    // hooks: an owner on acme only; beta falls back to repo hooks.
    let r = block_on(
        f.host
            .validate_credential(&record(&f, "hooks", CredKind::ApiToken)),
    )
    .unwrap();
    assert!(r.accepted, "{r:?}");
    assert!(r.warnings.iter().any(|w| w.contains("\"beta\"")), "{r:?}");
    // inventory access token: /2.0/user refuses it (inferred), listing works.
    let mut rec = record(&f, "inv", CredKind::GroupOrProjectToken);
    rec.expires_at = None;
    let r = block_on(f.host.validate_credential(&rec)).unwrap();
    assert!(r.accepted, "{r:?}");
    assert!(r.warnings.iter().any(|w| w.contains("expiry unknown")));
    assert_clean(&f.swap.current());

    // App passwords are refused before anything is sent.
    let before = f.swap.current().log().len();
    let r = block_on(
        f.host
            .validate_credential(&record(&f, "perms", CredKind::AppPassword)),
    )
    .unwrap();
    assert!(!r.accepted);
    assert!(r.rejections.iter().any(|x| x == APP_PASSWORD_REMOVED));
    // A declared kind that contradicts the configuration, an expired
    // token, another host: refused, nothing sent.
    let r = block_on(f.host.validate_credential(&record(
        &f,
        "perms",
        CredKind::GroupOrProjectToken,
    )))
    .unwrap();
    assert!(!r.accepted);
    let mut rec = record(&f, "perms", CredKind::ApiToken);
    rec.host = HostId::new("other").unwrap();
    assert!(!block_on(f.host.validate_credential(&rec)).unwrap().accepted);
    let rec = record(&f, "perms", CredKind::Pat);
    assert!(!block_on(f.host.validate_credential(&rec)).unwrap().accepted);
    assert_eq!(f.swap.current().log().len(), before);
    let mut rec = record(&f, "perms", CredKind::ApiToken);
    rec.expires_at = Some(UnixMillis(1));
    let r = block_on(f.host.validate_credential(&rec)).unwrap();
    assert!(r.rejections.iter().any(|x| x == "token expired"), "{r:?}");
}

#[test]
fn credential_validation_refusals_over_the_wire() {
    // perms account is not an admin of beta.
    let mut t = replay();
    let access = serde_json::json!({"pagelen": 100, "size": 2, "page": 1, "values": [
        {"administrator": true, "workspace": {"uuid": uuid_of("workspaces", "acme"), "slug": "acme"}},
        {"administrator": false, "workspace": {"uuid": uuid_of("workspaces", "beta"), "slug": "beta"}},
    ]});
    t.add(
        key("perms", "/2.0/user/workspaces?pagelen=100&page=1"),
        json(200, access),
    );
    let f = fx_with(t, cfg());
    let r = block_on(
        f.host
            .validate_credential(&record(&f, "perms", CredKind::ApiToken)),
    )
    .unwrap();
    assert!(!r.accepted);
    assert!(
        r.rejections
            .iter()
            .any(|x| x.contains("workspace admin on \"beta\"")),
        "{r:?}"
    );
    // The permission endpoint refuses (missing scope or demoted account).
    let mut t = replay();
    t.add(
        key(
            "perms",
            &format!(
                "/2.0/workspaces/{}/permissions/repositories?pagelen=1&page=1",
                enc(&uuid_of("workspaces", "acme"))
            ),
        ),
        json(
            403,
            serde_json::json!({"type": "error", "error": {"message": "no"}}),
        ),
    );
    let f = fx_with(t, cfg());
    let r = block_on(
        f.host
            .validate_credential(&record(&f, "perms", CredKind::ApiToken)),
    )
    .unwrap();
    assert!(!r.accepted, "{r:?}");
    // A declared access token whose /2.0/user answers is contradicted.
    let mut t = replay();
    t.add(
        key("inv", "/2.0/user"),
        json(
            200,
            serde_json::json!({"uuid": uuid_of("accounts", "sync")}),
        ),
    );
    let f = fx_with(t, cfg());
    let r = block_on(
        f.host
            .validate_credential(&record(&f, "inv", CredKind::GroupOrProjectToken)),
    )
    .unwrap();
    assert!(!r.accepted);
    assert!(r.rejections[0].contains("contradicted"), "{r:?}");
    // A 401 on whoami is the credential's failure.
    let mut t = replay();
    t.add(
        key("perms", "/2.0/user"),
        json(
            401,
            serde_json::json!({"type": "error", "error": {"message": "Unauthorized"}}),
        ),
    );
    let f = fx_with(t, cfg());
    assert_eq!(
        class(block_on(f.host.validate_credential(&record(
            &f,
            "perms",
            CredKind::ApiToken
        )))),
        ErrorClass::CredentialFailure
    );
}

/// A delegated OAuth token must come from the authorization-code grant
/// and carry the `repository` scope (§21.2); the role is checked here, the
/// per-user listing is a later slice.
#[test]
fn delegated_tokens_are_checked_at_config_and_validation() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("u");
    std::fs::write(&p, "user-token").unwrap();
    std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let mk = |grant| BbcIdentity {
        secret: SecretRef::File(p.clone()),
        cred: BbcCred::OAuth(grant),
        roles: [BbcRole::User].into(),
        account_uuid: Some(uuid_of("accounts", "owner")),
    };
    let perms_p = dir.path().join("perms");
    std::fs::write(&perms_p, "perms-token").unwrap();
    std::fs::set_permissions(
        &perms_p,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();
    let perms = BbcIdentity {
        secret: SecretRef::File(perms_p),
        cred: BbcCred::ApiToken,
        roles: [BbcRole::Perms].into(),
        account_uuid: None,
    };
    let build = |u: BbcIdentity| {
        BbcHost::new(
            HostId::new("bbc").unwrap(),
            Arc::new(replay()),
            BTreeMap::from([
                (IdentityId("perms".into()), perms.clone()),
                (IdentityId("u".into()), u),
            ]),
            cfg(),
        )
    };
    assert!(build(mk(OAuthGrant::Implicit)).is_err());
    assert!(build(mk(OAuthGrant::ClientCredentials)).is_err());
    let h = build(mk(OAuthGrant::AuthorizationCode)).unwrap();
    let rec = CredentialRecord {
        id: IdentityId("u".into()),
        host: HostId::new("bbc").unwrap(),
        role: IdentityRole::User,
        principal: None,
        kind: CredKind::OAuth,
        secret: SecretRef::File(p.clone()),
        scopes: vec![],
        expires_at: None,
    };
    let r = block_on(h.validate_credential(&rec)).unwrap();
    assert!(!r.accepted);
    assert!(r.rejections.iter().any(|x| x.contains("repository")));
    // A user identity can never act for inventory.
    let u = Identity {
        id: IdentityId("u".into()),
        host: HostId::new("bbc").unwrap(),
    };
    assert_eq!(
        class(block_on(h.list_repos(&u, None))),
        ErrorClass::CredentialFailure
    );
}

// ---- slice 2: permissions, user-centric sync, webhooks ------------------

use lanternfish_scm::host::{
    Delivery, Hint, ReceiverTarget, SubHealth, SubScope, Subscription, UserCredHandle,
};
use lanternfish_scm::hosts::bbcloud::{RepoGrants, deny_evidence, loss, verifier};
use lanternfish_scm::model::{
    AclUnit, HostAccount, LossReason, PermSnapshot, SnapshotScope, Subject,
};
use lanternfish_scm::receiver::{Limits, Reject, SubEntry, receive, sign_hex};

fn acct(name: &str) -> Subject {
    Subject::Account(uuid_of("accounts", name))
}

fn subjects(s: &PermSnapshot) -> Vec<Subject> {
    s.grants.iter().map(|g| g.subject.clone()).collect()
}

fn snap_of<'a>(snaps: &'a [PermSnapshot], name: &str) -> &'a PermSnapshot {
    let want = RepoKey::new(HostId::new("bbc").unwrap(), hid(name));
    snaps
        .iter()
        .find(|s| s.scope == SnapshotScope::Repo { repo: want.clone() })
        .unwrap_or_else(|| panic!("no snapshot for {name}"))
}

fn perm_path(ws: &str, page: u64) -> String {
    format!(
        "/2.0/workspaces/{}/permissions/repositories?pagelen=2&sort=repository.created_on&page={page}",
        enc(&uuid_of("workspaces", ws))
    )
}

fn perm_row(repo: &str, ws: &str, who: &str, perm: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "repository_permission", "permission": perm,
        "user": {"type": "user", "uuid": uuid_of("accounts", who)},
        "repository": {"type": "repository", "uuid": uuid_of("repos", repo),
                        "full_name": format!("{ws}/{repo}")},
    })
}

/// A one-page acme permission listing with exactly `rows`.
fn acme_perms(rows: serde_json::Value) -> Response {
    let n = rows.as_array().unwrap().len() as u64;
    json(
        200,
        serde_json::json!({"pagelen": 2, "size": n, "page": 1, "values": rows}),
    )
}

fn acme_sweep(f: &Fx) -> Result<Vec<PermSnapshot>, HostError> {
    block_on(f.host.sweep_perms(&f.perms, 0)).map(|s| s.snapshots)
}

/// Effective rows (group access already folded in) map to account grants
/// keyed by uuid; `none` grants nothing; a public repo also grants
/// `Anonymous`; a private repo with no granting row is incomplete; no
/// group subject is ever emitted (§21.4).
#[test]
fn bulk_sweep_maps_effective_rows() {
    let f = fx();
    let before = UnixMillis::now();
    list(&f).unwrap();
    let after_list = UnixMillis::now();
    let sweep = block_on(f.host.sweep_perms(&f.perms, 0)).unwrap();
    assert!(sweep.skipped.is_empty());
    let snaps = sweep.snapshots;
    assert_eq!(snaps.len(), 3, "app, lib, tools");
    let app = snap_of(&snaps, "app");
    let set = |v: Vec<Subject>| v.into_iter().collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        set(subjects(app)),
        set(vec![acct("sync"), acct("alice"), acct("bob")])
    );
    assert!(app.complete && app.lossy.is_empty());
    assert_eq!(app.visibility, Some(Visibility::Private));
    assert!(
        !subjects(app).contains(&acct("carol")),
        "`none` is never a grant"
    );
    // `as_of` is no later than the listing row the visibility came from.
    assert!(app.as_of >= before && app.as_of <= after_list);
    let lib = snap_of(&snaps, "lib");
    assert!(subjects(lib).contains(&Subject::Anonymous));
    assert!(subjects(lib).contains(&acct("dave")));
    assert_eq!(lib.visibility, Some(Visibility::Public));
    let tools = snap_of(&snaps, "tools");
    assert!(tools.grants.is_empty());
    assert!(!tools.complete);
    assert_eq!(
        tools.lossy,
        vec![LossReason::Other(loss::EMPTY_EFFECTIVE.into())]
    );
    for s in &snaps {
        assert!(
            s.grants
                .iter()
                .all(|g| matches!(g.subject, Subject::Account(_) | Subject::Anonymous)),
            "no group subjects"
        );
        assert_eq!(s.identity, f.perms.id);
    }
    let beta = block_on(f.host.sweep_perms(&f.perms, 1)).unwrap().snapshots;
    assert_eq!(subjects(snap_of(&beta, "site")), vec![acct("alice")]);
    assert_clean(&f.swap.current());
    // Only the perms identity may sweep.
    assert_eq!(
        class(block_on(f.host.sweep_perms(&f.inv, 0))),
        ErrorClass::CredentialFailure
    );
}

/// Every anomaly fails the whole workspace sweep: nothing is returned for
/// any repo of it (S4). A 401/403 is `PermsUnreadable`, never "no access".
#[test]
fn bulk_sweep_is_all_or_nothing() {
    let p1 = perm_path("acme", 1);
    let p2 = perm_path("acme", 2);
    type Edits = Vec<(String, Response)>;
    let cases: Vec<(&str, Edits, ErrorClass)> = vec![
        (
            "a later page fails",
            vec![(p2.clone(), json(500, serde_json::json!({})))],
            ErrorClass::Transient,
        ),
        (
            "unknown permission value",
            vec![(
                p1.clone(),
                acme_perms(serde_json::json!([perm_row(
                    "app", "acme", "alice", "owner"
                )])),
            )],
            ErrorClass::Protocol,
        ),
        (
            "row from another workspace",
            vec![(
                p1.clone(),
                acme_perms(serde_json::json!([perm_row(
                    "app", "beta", "alice", "read"
                )])),
            )],
            ErrorClass::Protocol,
        ),
        (
            "same pair, two values",
            vec![(
                p1.clone(),
                acme_perms(serde_json::json!([
                    perm_row("app", "acme", "alice", "read"),
                    perm_row("app", "acme", "alice", "none"),
                ])),
            )],
            // Any repeat is Transient: a row may be missing (R111 review M1).
            ErrorClass::Transient,
        ),
        (
            "row without a user",
            vec![(
                p1.clone(),
                acme_perms(serde_json::json!([{
                    "permission": "read",
                    "repository": {"uuid": uuid_of("repos", "app")},
                }])),
            )],
            ErrorClass::Protocol,
        ),
        (
            "sync account demoted",
            vec![(
                p1.clone(),
                json(
                    403,
                    serde_json::json!({"type": "error", "error": {"message": "Forbidden"}}),
                ),
            )],
            ErrorClass::PermsUnreadable,
        ),
        (
            "token revoked",
            vec![(
                p1.clone(),
                json(
                    401,
                    serde_json::json!({"type": "error", "error": {"message": "Unauthorized"}}),
                ),
            )],
            ErrorClass::PermsUnreadable,
        ),
    ];
    for (what, edits, want) in cases {
        let mut t = replay();
        for (p, r) in edits {
            t.add(key("perms", &p), r);
        }
        let f = fx_with(t, cfg());
        list(&f).unwrap();
        assert_eq!(class(acme_sweep(&f)), want, "{what}");
    }
    // A row for a repo the inventory has not seen yet (created mid-sweep)
    // is a discovery hint, not a failure and not a grant.
    let mut t = replay();
    let ghost = "{d0000000-0000-4000-8000-0000000000ff}";
    let mut row = perm_row("app", "acme", "alice", "read");
    row["repository"]["uuid"] = ghost.into();
    t.add(key("perms", &p1), acme_perms(serde_json::json!([row])));
    let f = fx_with(t, cfg());
    list(&f).unwrap();
    let snaps = acme_sweep(&f).unwrap();
    assert!(snaps.iter().all(|s| s.grants.iter().all(|g| match &g.unit {
        AclUnit::Repo { repo } => repo.repo.as_str() != ghost,
        _ => true,
    })));
    assert_eq!(
        f.host.take_discovered(),
        std::collections::BTreeSet::from([ghost.to_string()])
    );
    // `app` lost its rows in this answer: private, nothing granted,
    // incomplete (never "confirmed: nobody").
    assert!(!snap_of(&snaps, "app").complete);
}

/// Repos seeded from the store but not listed in this process have no
/// fresh visibility: they get no snapshot and are reported as skipped.
#[test]
fn sweep_skips_repos_without_a_fresh_listing() {
    let f = fx();
    let app = RepoMeta {
        key: RepoKey::new(HostId::new("bbc").unwrap(), hid("app")),
        repo_id: "bbc/acme/app".into(),
        clone_url: format!("{GIT}/acme/app.git"),
        default_branch: None,
        visibility: Visibility::Public,
        archived: false,
        disabled: false,
        fork_of: None,
        repository_access_private: false,
        guest_audience: Default::default(),
        etag: None,
        updated_at: None,
    };
    assert!(f.host.remember(&app));
    let s = block_on(f.host.sweep_perms(&f.perms, 0)).unwrap();
    assert!(
        s.snapshots.is_empty(),
        "no Anonymous from a stored visibility"
    );
    assert_eq!(s.skipped, vec![hid("app")]);
}

/// The per-repo endpoint: fresh visibility from `get_repo` first, then
/// every page; a row naming another repo fails it.
#[test]
fn per_repo_sync() {
    let f = fx();
    list(&f).unwrap();
    let s = block_on(f.host.sync_perms_repo(&f.perms, &hid("app"))).unwrap();
    assert_eq!(subjects(&s).len(), 3);
    assert!(subjects(&s).contains(&acct("bob")));
    assert!(s.complete);
    assert_clean(&f.swap.current());
    assert_eq!(
        class(block_on(f.host.sync_perms_repo(&f.inv, &hid("app")))),
        ErrorClass::CredentialFailure
    );
    let mut t = replay();
    let path = format!(
        "/2.0/workspaces/{}/permissions/repositories/{}?pagelen=2&page=1",
        enc(&uuid_of("workspaces", "acme")),
        enc(&uuid_of("repos", "app"))
    );
    t.add(
        key("perms", &path),
        acme_perms(serde_json::json!([perm_row(
            "tools", "acme", "alice", "read"
        )])),
    );
    let f = fx_with(t, cfg());
    list(&f).unwrap();
    assert_eq!(
        class(block_on(f.host.sync_perms_repo(&f.perms, &hid("app")))),
        ErrorClass::Protocol
    );
}

fn handle(f: &Fx, who: &str) -> UserCredHandle {
    UserCredHandle {
        identity: IdentityId(format!("user-{who}")),
        account: HostAccount {
            host: f.host_id.clone(),
            account: uuid_of("accounts", who),
        },
    }
}

fn current(snaps: &[PermSnapshot]) -> Vec<RepoGrants> {
    snaps
        .iter()
        .map(|s| {
            let SnapshotScope::Repo { repo } = &s.scope else {
                unreachable!()
            };
            RepoGrants {
                repo: repo.clone(),
                visibility: s.visibility.unwrap(),
                as_of: s.as_of,
                subjects: subjects(s),
            }
        })
        .collect()
}

/// The user's own token lists the private repos it can read (groups
/// included, no `role`); a complete listing that omits a repo the
/// repo-scope snapshot grants that user is deny evidence (§21.5).
#[test]
fn user_centric_sync_and_deny_evidence() {
    let f = fx();
    list(&f).unwrap();
    let mut repo_snaps = acme_sweep(&f).unwrap();
    repo_snaps.extend(block_on(f.host.sweep_perms(&f.perms, 1)).unwrap().snapshots);
    let alice = block_on(f.host.sync_perms_user(&handle(&f, "alice"))).unwrap();
    assert!(alice.complete);
    let units: Vec<String> = alice
        .grants
        .iter()
        .map(|g| g.unit.repo().repo.as_str().to_string())
        .collect();
    assert_eq!(units.len(), 2);
    assert!(units.contains(&uuid_of("repos", "app")) && units.contains(&uuid_of("repos", "site")));
    assert!(alice.grants.iter().all(|g| g.subject == acct("alice")));
    assert!(deny_evidence(&f.host, &alice, &current(&repo_snaps)).is_empty());
    let bob = block_on(f.host.sync_perms_user(&handle(&f, "bob"))).unwrap();
    assert!(bob.complete && bob.grants.is_empty());
    let ev = deny_evidence(&f.host, &bob, &current(&repo_snaps));
    assert_eq!(
        ev,
        vec![RepoKey::new(HostId::new("bbc").unwrap(), hid("app"))]
    );
    // A grant newer than the listing is not evidence (it may postdate it).
    let mut newer = current(&repo_snaps);
    for g in &mut newer {
        g.as_of = UnixMillis(bob.as_of.0 + 1);
    }
    assert!(deny_evidence(&f.host, &bob, &newer).is_empty());
    // An incomplete listing is never evidence.
    let mut partial = bob.clone();
    partial.complete = false;
    assert!(deny_evidence(&f.host, &partial, &current(&repo_snaps)).is_empty());
    let t = f.swap.current();
    assert_clean(&t);
    // Each user's calls carry only that user's token.
    let users: Vec<_> = t
        .log()
        .into_iter()
        .filter(|r| r.header("Authorization").unwrap().expose() == "Bearer bob-token")
        .collect();
    assert_eq!(users.len(), 3, "whoami + one page per workspace");
    // Off by config (B3 answered "narrower"): no evidence.
    let f2 = fx_with(
        replay(),
        BbcConfig {
            user_listing_denies: false,
            ..cfg()
        },
    );
    assert!(deny_evidence(&f2.host, &bob, &current(&repo_snaps)).is_empty());
}

/// A delegated token is accepted only for its own account, and every
/// failure is that user's credential failure (never a revocation).
#[test]
fn user_centric_fails_closed() {
    // Before any listing: workspaces unresolved, nothing is sent.
    let f = fx();
    assert_eq!(
        class(block_on(f.host.sync_perms_user(&handle(&f, "alice")))),
        ErrorClass::Transient
    );
    // A handle pairing alice's token with bob's account.
    let mut h = handle(&f, "alice");
    h.account.account = uuid_of("accounts", "bob");
    assert_eq!(
        class(block_on(f.host.sync_perms_user(&h))),
        ErrorClass::CredentialFailure
    );
    // A sync identity is not a delegated token.
    let mut h = handle(&f, "alice");
    h.identity = f.perms.id.clone();
    assert_eq!(
        class(block_on(f.host.sync_perms_user(&h))),
        ErrorClass::CredentialFailure
    );
    assert!(f.swap.current().log().is_empty());
    // The token answers for another account.
    let mut t = replay();
    t.add(
        key("alice", "/2.0/user"),
        json(200, serde_json::json!({"uuid": uuid_of("accounts", "bob")})),
    );
    let f = fx_with(t, cfg());
    list(&f).unwrap();
    assert_eq!(
        class(block_on(f.host.sync_perms_user(&handle(&f, "alice")))),
        ErrorClass::CredentialFailure
    );
    // 401 (expired, refresh failed) on the listing: that user's credential
    // failure (the state ages, S4).
    let beta_listing = format!(
        "/2.0/repositories/{}?q=is_private%3Dtrue&pagelen=2&sort=created_on&page=1",
        enc(&uuid_of("workspaces", "beta"))
    );
    let mut t = replay();
    t.add(
        key("alice", &beta_listing),
        json(401, serde_json::json!({})),
    );
    let f = fx_with(t, cfg());
    list(&f).unwrap();
    assert_eq!(
        class(block_on(f.host.sync_perms_user(&handle(&f, "alice")))),
        ErrorClass::CredentialFailure,
    );
    // 403 or 404 on one workspace's listing: the user lost access to it.
    // That workspace grants nothing (its earlier grants are retracted when
    // this commits); the others still do; incomplete (never deny evidence).
    for status in [403u16, 404] {
        let mut t = replay();
        t.add(
            key("alice", &beta_listing),
            json(status, serde_json::json!({})),
        );
        let f = fx_with(t, cfg());
        list(&f).unwrap();
        let s = block_on(f.host.sync_perms_user(&handle(&f, "alice"))).unwrap();
        assert!(!s.complete, "{status}");
        assert_eq!(
            s.lossy,
            vec![LossReason::Other(loss::WORKSPACE_REFUSED.into())]
        );
        let repos: Vec<String> = s
            .grants
            .iter()
            .map(|g| g.unit.repo().repo.as_str().to_string())
            .collect();
        assert_eq!(repos, vec![uuid_of("repos", "app")], "{status}");
    }
    // A repo the inventory does not know: a discovery hint, and the
    // snapshot is incomplete (so it is never deny evidence).
    let mut t = replay();
    let p = format!(
        "/2.0/repositories/{}?q=is_private%3Dtrue&pagelen=2&sort=created_on&page=1",
        enc(&uuid_of("workspaces", "beta"))
    );
    let ghost = "{d0000000-0000-4000-8000-0000000000fe}";
    t.add(
        key("alice", &p),
        json(
            200,
            serde_json::json!({"pagelen": 2, "size": 1, "page": 1, "values": [
                {"uuid": ghost, "slug": "new", "full_name": "beta/new", "is_private": true}
            ]}),
        ),
    );
    let f = fx_with(t, cfg());
    list(&f).unwrap();
    let s = block_on(f.host.sync_perms_user(&handle(&f, "alice"))).unwrap();
    assert!(!s.complete);
    assert_eq!(
        s.lossy,
        vec![LossReason::Other(loss::UNKNOWN_LISTED.into())]
    );
    assert!(f.host.take_discovered().contains(ghost));
}

/// The adapter caps its own use of a user's hourly allowance (§21.5):
/// over the cap that user's sync is `Throttled` on their own bucket, and
/// other users are unaffected.
#[test]
fn user_calls_are_capped_per_user() {
    let f = fx_with(
        replay(),
        BbcConfig {
            user_calls_per_hour: 2,
            ..cfg()
        },
    );
    list(&f).unwrap();
    let e = block_on(f.host.sync_perms_user(&handle(&f, "alice"))).unwrap_err();
    match e {
        HostError::Throttled { bucket, .. } => {
            assert_eq!(bucket, BucketId("user-rest:user-alice".into()))
        }
        other => panic!("{other:?}"),
    }
    // Two calls were sent, the third refused before sending.
    let sent = |who: &str| {
        f.swap
            .current()
            .log()
            .iter()
            .filter(|r| {
                r.header("Authorization").unwrap().expose() == format!("Bearer {who}-token")
            })
            .count()
    };
    assert_eq!(sent("alice"), 2);
    assert_eq!(
        class(block_on(f.host.sync_perms_user(&handle(&f, "bob")))),
        ErrorClass::Throttled,
        "bob needs three calls too"
    );
    assert_eq!(sent("bob"), 2);
}

fn hook_target(f: &Fx, secret: &str) -> ReceiverTarget {
    // One file per secret: the targets of one test coexist.
    let p = f._dir.path().join(format!("hook-secret-{}", secret.len()));
    std::fs::write(&p, secret).unwrap();
    std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    ReceiverTarget {
        url: "https://hooks.example.com/bbc/acme".into(),
        secret: Some(SecretRef::File(p)),
    }
}

const HOOK_SECRET: &str = "0123456789abcdef0123456789abcdef";

/// A workspace hook: POSTed by the hooks identity with a non-empty secret
/// and the workspace events, to a public https URL only (§21.6).
#[test]
fn subscribe_workspace_hook() {
    let f = fx();
    let ws = SubScope::Workspace("acme".into());
    let sub = block_on(
        f.host
            .subscribe(&f.hooks, &ws, &hook_target(&f, HOOK_SECRET)),
    )
    .unwrap();
    assert_eq!(sub.host_sub_id, Some(uuid_of("hooks", "acme")));
    assert_eq!(
        sub.target_url.as_deref(),
        Some("https://hooks.example.com/bbc/acme")
    );
    let t = f.swap.current();
    assert_clean(&t);
    let post = t
        .log()
        .into_iter()
        .find(|r| r.method == Method::Post)
        .unwrap();
    assert_eq!(
        post.header("Content-Type").unwrap().expose(),
        "application/json"
    );
    let body: serde_json::Value = serde_json::from_slice(post.body.as_ref().unwrap()).unwrap();
    assert_eq!(body["secret"], HOOK_SECRET);
    assert_eq!(body["active"], true);
    assert!(
        body["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| !e.as_str().unwrap().starts_with("issue:"))
    );
    assert!(
        body["events"]
            .as_array()
            .unwrap()
            .contains(&"repo:push".into())
    );
    assert_eq!(
        block_on(f.host.subscription_health(&f.hooks, &sub)).unwrap(),
        SubHealth::Healthy
    );

    // Refused before anything is sent.
    let f = fx();
    for (what, target) in [
        ("empty secret", hook_target(&f, "")),
        ("short secret", hook_target(&f, "short")),
        (
            "no secret",
            ReceiverTarget {
                url: "https://hooks.example.com/x".into(),
                secret: None,
            },
        ),
        (
            "private address",
            ReceiverTarget {
                url: "https://10.1.2.3/x".into(),
                ..hook_target(&f, HOOK_SECRET)
            },
        ),
        (
            "loopback",
            ReceiverTarget {
                url: "https://127.0.0.1:8443/x".into(),
                ..hook_target(&f, HOOK_SECRET)
            },
        ),
        (
            "plain http",
            ReceiverTarget {
                url: "http://hooks.example.com/x".into(),
                ..hook_target(&f, HOOK_SECRET)
            },
        ),
        (
            "internal name",
            ReceiverTarget {
                url: "https://lanternfish.internal/x".into(),
                ..hook_target(&f, HOOK_SECRET)
            },
        ),
    ] {
        assert!(
            block_on(f.host.subscribe(&f.hooks, &ws, &target)).is_err(),
            "{what}"
        );
    }
    let target = hook_target(&f, HOOK_SECRET);
    assert_eq!(
        class(block_on(f.host.subscribe(&f.inv, &ws, &target))),
        ErrorClass::CredentialFailure,
        "only the hooks identity"
    );
    assert!(f.swap.current().log().is_empty());
    assert!(
        block_on(
            f.host
                .subscribe(&f.hooks, &SubScope::Workspace("other".into()), &target)
        )
        .is_err()
    );

    // Not an owner (403), or a hook the host stored without a secret.
    let post_key = || ReplayKey {
        method: Method::Post,
        path_and_query: format!(
            "/2.0/workspaces/{}/hooks",
            enc(&uuid_of("workspaces", "acme"))
        ),
        sudo: Some("hooks".into()),
    };
    let mut t = replay();
    t.add(post_key(), json(403, serde_json::json!({})));
    let f = fx_with(t, cfg());
    assert!(
        block_on(
            f.host
                .subscribe(&f.hooks, &ws, &hook_target(&f, HOOK_SECRET))
        )
        .is_err()
    );
    let mut t = replay();
    t.add(
        post_key(),
        json(
            201,
            serde_json::json!({"uuid": uuid_of("hooks", "acme"), "active": true, "secret_set": false}),
        ),
    );
    let f = fx_with(t, cfg());
    assert!(
        block_on(
            f.host
                .subscribe(&f.hooks, &ws, &hook_target(&f, HOOK_SECRET))
        )
        .is_err()
    );
}

/// Health reads the hook back: missing, unmanaged, disabled, another URL,
/// unsigned (`secret_set = false`) and missing events all show (§21.6).
#[test]
fn subscription_health_states() {
    let sub = Subscription {
        id: "bbc:hook:x".into(),
        host: HostId::new("bbc").unwrap(),
        host_sub_id: Some(uuid_of("hooks", "acme")),
        scope: SubScope::Workspace("acme".into()),
        target_url: Some("https://hooks.example.com/bbc/acme".into()),
    };
    let path = format!(
        "/2.0/workspaces/{}/hooks/{}",
        enc(&uuid_of("workspaces", "acme")),
        enc(&uuid_of("hooks", "acme"))
    );
    let rec = || {
        stand()["exchanges"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["path"] == path.as_str())
            .unwrap()["body"]
            .clone()
    };
    let with = |edit: &dyn Fn(&mut serde_json::Value)| {
        let mut b = rec();
        edit(&mut b);
        json(200, b)
    };
    let cases: Vec<(Response, SubHealth)> = vec![
        (json(404, serde_json::json!({})), SubHealth::Missing),
        (json(403, serde_json::json!({})), SubHealth::Unmanaged),
        (
            with(&|b| b["active"] = false.into()),
            SubHealth::Disabled { by_host: false },
        ),
        (
            with(&|b| b["url"] = "https://elsewhere.example.com/".into()),
            SubHealth::Degraded("hook points at another URL".into()),
        ),
        (
            with(&|b| b["secret_set"] = false.into()),
            SubHealth::Degraded("secret not set".into()),
        ),
        (
            with(&|b| b["events"] = serde_json::json!(["repo:push"])),
            SubHealth::Degraded(
                "hook lacks events repo:updated, repo:transfer, repo:created, repo:deleted, repo:imported, project:updated".into(),
            ),
        ),
    ];
    for (resp, want) in cases {
        let mut t = replay();
        t.add(key("hooks", &path), resp);
        let f = fx_with(t, cfg());
        assert_eq!(
            block_on(f.host.subscription_health(&f.hooks, &sub)).unwrap(),
            want
        );
    }
}

fn delivery_headers(event: &str, sig: Option<String>, request: &str) -> Vec<(String, String)> {
    let mut h = vec![
        ("X-Event-Key".into(), event.into()),
        ("X-Request-UUID".into(), request.into()),
        ("X-Attempt-Number".into(), "1".into()),
    ];
    if let Some(s) = sig {
        h.push(("X-Hub-Signature".into(), s));
    }
    h
}

fn bbc_sub(secret: &str, dir: &std::path::Path) -> SubEntry {
    let p = dir.join("sub-secret");
    std::fs::write(&p, secret).unwrap();
    std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    SubEntry {
        id: "bbc:hook:1".into(),
        host: HostId::new("bbc").unwrap(),
        verifier: verifier(SecretRef::File(p).resolve().unwrap()),
    }
}

/// Deliveries end to end: the MAC over the raw body, unsigned and
/// oversized bodies refused, a replay yields the same hints and only a
/// counter changes, and each event key maps to its hint (§21.6, §8).
#[test]
fn deliveries_are_verified_then_parsed() {
    let f = fx();
    list(&f).unwrap();
    let sub = bbc_sub(HOOK_SECRET, f._dir.path());
    let host = HostId::new("bbc").unwrap();
    let app = uuid_of("repos", "app");
    // A real push body carries commits and `changes[]` with tips: ignored.
    let body = serde_json::to_vec(&serde_json::json!({
        "repository": {"type": "repository", "uuid": app, "full_name": "acme/app"},
        "push": {"changes": [{"new": {"target": {"hash": "f".repeat(40)}}, "truncated": true}]},
    }))
    .unwrap();
    let sig = format!("sha256={}", sign_hex(HOOK_SECRET.as_bytes(), &body));
    let ok = receive(
        &host,
        Some(&sub),
        &delivery_headers("repo:push", Some(sig.clone()), "r-1"),
        &body[..],
        Limits::default(),
    );
    assert_eq!(ok.status, 204);
    let d = ok.delivery.unwrap();
    let hints = f.host.parse_hint(&d);
    assert_eq!(hints, vec![Hint::Refs { repo: hid("app") }]);
    // Replayed (or retried) verbatim: accepted, the same hint, counted.
    let again = receive(
        &host,
        Some(&sub),
        &delivery_headers("repo:push", Some(sig.clone()), "r-1"),
        &body[..],
        Limits::default(),
    )
    .delivery
    .unwrap();
    assert_eq!(f.host.parse_hint(&again), hints);
    assert_eq!(f.host.delivery_stats().replays, 1);
    // Unsigned (secret_set = false on the host), a flipped byte, another
    // secret, oversized: all refused, all answered 204.
    let mut flipped = body.clone();
    *flipped.last_mut().unwrap() ^= 1;
    type Headers = Vec<(String, String)>;
    let cases: Vec<(Headers, Vec<u8>, Limits, Reject)> = vec![
        (
            delivery_headers("repo:push", None, "r-2"),
            body.clone(),
            Limits::default(),
            Reject::MissingSignature,
        ),
        (
            delivery_headers("repo:push", Some(sig.clone()), "r-3"),
            flipped,
            Limits::default(),
            Reject::BadSignature,
        ),
        (
            delivery_headers(
                "repo:push",
                Some(format!(
                    "sha256={}",
                    sign_hex(b"another-secret-entirely!", &body)
                )),
                "r-4",
            ),
            body.clone(),
            Limits::default(),
            Reject::BadSignature,
        ),
        (
            delivery_headers("repo:push", Some(sig.clone()), "r-5"),
            body.clone(),
            Limits {
                hard_cap: 16,
                max_body: 8,
            },
            Reject::Oversized,
        ),
    ];
    for (h, b, l, want) in cases {
        let o = receive(&host, Some(&sub), &h, &b[..], l);
        assert_eq!(o.status, 204);
        assert_eq!(o.delivery.unwrap_err(), want);
    }
    // An empty subscription secret accepts nothing, even correctly signed.
    let empty = bbc_sub("", f._dir.path());
    let o = receive(
        &host,
        Some(&empty),
        &delivery_headers(
            "repo:push",
            Some(format!("sha256={}", sign_hex(b"", &body))),
            "r-6",
        ),
        &body[..],
        Limits::default(),
    );
    assert_eq!(o.delivery.unwrap_err(), Reject::EmptySecret);

    // Event keys (parse only; the delivery is taken as verified here).
    let deliver = |key: Option<&str>, body: serde_json::Value, truncated: bool| {
        let mut headers = vec![];
        if let Some(k) = key {
            headers.push(("x-event-key".to_string(), k.to_string()));
        }
        f.host.parse_hint(&Delivery {
            subscription: "s".into(),
            headers,
            body_prefix: serde_json::to_vec(&body).unwrap(),
            truncated,
        })
    };
    let unparsed = vec![Hint::Unparsed {
        subscription: "s".into(),
    }];
    let repo_body = serde_json::json!({"repository": {"uuid": app}});
    for k in [
        "repo:updated",
        "repo:transfer",
        "repo:created",
        "repo:imported",
        "repo:deleted",
    ] {
        assert_eq!(
            deliver(Some(k), repo_body.clone(), false),
            vec![Hint::RepoLifecycle { repo: hid("app") }],
            "{k}"
        );
    }
    for k in [
        "pullrequest:created",
        "pullrequest:push",
        "repo:commit_status_created",
    ] {
        assert_eq!(
            deliver(Some(k), repo_body.clone(), false),
            vec![Hint::Refs { repo: hid("app") }],
            "{k}"
        );
    }
    // project:updated fans out to every known repo of the project.
    let p1 = uuid_of("projects", "P1");
    let mut got = deliver(
        Some("project:updated"),
        serde_json::json!({"project": {"uuid": p1}}),
        false,
    );
    got.sort_by_key(|h| format!("{h:?}"));
    let mut want = vec![
        Hint::RepoLifecycle { repo: hid("app") },
        Hint::RepoLifecycle { repo: hid("lib") },
    ];
    want.sort_by_key(|h| format!("{h:?}"));
    assert_eq!(got, want);
    // A project no known repo is in: poll everything rather than miss one.
    assert_eq!(
        deliver(
            Some("project:updated"),
            serde_json::json!({"project": {"uuid": "{c0000000-0000-4000-8000-0000000000ff}"}}),
            false
        ),
        unparsed
    );
    // Truncated, unparseable, no key: everything the subscription covers.
    assert_eq!(
        deliver(Some("repo:push"), repo_body.clone(), true),
        unparsed
    );
    assert_eq!(deliver(None, repo_body.clone(), false), unparsed);
    assert_eq!(
        f.host.parse_hint(&Delivery {
            subscription: "s".into(),
            headers: vec![("X-Event-Key".into(), "repo:push".into())],
            body_prefix: b"{not json".to_vec(),
            truncated: false,
        }),
        unparsed
    );
    // No repository and not a project event: dropped and counted.
    let before = f.host.delivery_stats().dropped;
    assert!(deliver(Some("issue:created"), serde_json::json!({}), false).is_empty());
    assert_eq!(f.host.delivery_stats().dropped, before + 1);
}

/// Health and subscribe on a repo hook use the repo-hook path and events.
#[test]
fn repo_hook_path_and_events() {
    let mut t = replay();
    let base = format!(
        "/2.0/repositories/{}/{}/hooks",
        enc(&uuid_of("workspaces", "acme")),
        enc(&uuid_of("repos", "app"))
    );
    let uid = "{f0000000-0000-4000-8000-000000000009}";
    t.add(
        ReplayKey {
            method: Method::Post,
            path_and_query: base.clone(),
            sudo: Some("hooks".into()),
        },
        json(
            201,
            serde_json::json!({"uuid": uid, "active": true, "secret_set": true}),
        ),
    );
    let f = fx_with(t, cfg());
    list(&f).unwrap();
    let scope = SubScope::Repo(hid("app"));
    let sub = block_on(
        f.host
            .subscribe(&f.hooks, &scope, &hook_target(&f, HOOK_SECRET)),
    )
    .unwrap();
    assert_eq!(sub.host_sub_id.as_deref(), Some(uid));
    let post = f
        .swap
        .current()
        .log()
        .into_iter()
        .find(|r| r.method == Method::Post)
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(post.body.as_ref().unwrap()).unwrap();
    assert_eq!(
        body["events"],
        serde_json::json!(["repo:push", "repo:updated"])
    );
}

/// R61 B2: before and after every git exchange, the repo read by its uuid
/// still has the workspace and slug the clone URL is built from. A rename
/// (another repo may now hold the old slug), a transfer to the other
/// configured workspace, a stale stored URL, a repo gone or answered as
/// another, or another host's repo refuses. The refusal names no
/// repository or ref, and the check learns no move (that is the listing's).
#[test]
fn git_location_reads_the_uuid_and_compares_workspace_and_slug() {
    let f = fx();
    let metas = list(&f).unwrap();
    let app = metas
        .iter()
        .find(|m| m.key.repo == hid("app"))
        .unwrap()
        .clone();
    assert_eq!(app.clone_url, format!("{GIT}/acme/app.git"));
    let confirm = |url: &str| block_on(f.host.confirm_git_location(&f.inv, &app, url));
    confirm(&app.clone_url).unwrap();
    assert_eq!(
        class(confirm(&format!("{GIT}/acme/app-old.git"))),
        ErrorClass::Transient
    );
    let app_path = format!(
        "/2.0/repositories/{}/{}",
        enc(&uuid_of("workspaces", "acme")),
        enc(&uuid_of("repos", "app"))
    );
    let row = rows_of(&acme_path(1))[0].clone();
    assert_eq!(row["uuid"], uuid_of("repos", "app"));
    // Renamed.
    let mut renamed = row.clone();
    renamed["slug"] = "app-2".into();
    renamed["full_name"] = "acme/app-2".into();
    let mut t = replay();
    t.add(key("inv", &app_path), json(200, renamed));
    f.swap.set(t);
    let e = confirm(&app.clone_url).unwrap_err();
    assert_eq!(e.class(), ErrorClass::Transient);
    let msg = format!("{e} {e:?}");
    for s in [uuid_of("repos", "app").as_str(), "app", "acme", "refs/"] {
        assert!(!msg.contains(s), "{s} in {msg}");
    }
    // Transferred to the other configured workspace (a consistent row:
    // uuid, slug and full name all say beta): the row is valid, so the
    // URL comparison is what refuses (Transient), and the move is not
    // learned by the check.
    let mut moved = row.clone();
    moved["workspace"]["uuid"] = uuid_of("workspaces", "beta").into();
    moved["workspace"]["slug"] = "beta".into();
    moved["full_name"] = "beta/app".into();
    let mut t = replay();
    t.add(key("inv", &app_path), json(200, moved));
    f.swap.set(t);
    let _ = f.host.take_moves();
    let e = confirm(&app.clone_url);
    assert!(e.is_err());
    assert_eq!(
        class(e),
        ErrorClass::Transient,
        "the URL comparison refused"
    );
    assert!(f.host.take_moves().is_empty(), "the check learns no move");
    // Another repo at our uuid's path, and gone: refused.
    let mut other = row.clone();
    other["uuid"] = uuid_of("repos", "site").into();
    let mut t = replay();
    t.add(key("inv", &app_path), json(200, other));
    f.swap.set(t);
    assert!(confirm(&app.clone_url).is_err());
    let mut t = replay();
    t.add(
        key("inv", &app_path),
        json(
            404,
            serde_json::json!({"type": "error", "error": {"message": "x"}}),
        ),
    );
    f.swap.set(t);
    assert!(confirm(&app.clone_url).is_err());
    // The workspace renamed (its uuid kept): the clone URL is built from
    // the configured slug, which another account may now hold. Refused
    // by the check and by the listing (R61 review M1).
    let mut ws_renamed = row.clone();
    ws_renamed["workspace"]["slug"] = "acme-corp".into();
    ws_renamed["full_name"] = "acme-corp/app".into();
    let mut t = replay();
    t.add(key("inv", &app_path), json(200, ws_renamed.clone()));
    f.swap.set(t);
    assert!(confirm(&app.clone_url).is_err(), "renamed workspace");
    let mut t = replay();
    t.add(
        key("inv", &acme_path(1)),
        acme_page(1, serde_json::json!([ws_renamed]), 1, None),
    );
    f.swap.set(t);
    assert!(list(&f).is_err(), "a listing under a renamed workspace");
    // Only the full name carries the slug: it is compared.
    let mut by_name = row.clone();
    by_name["workspace"].as_object_mut().unwrap().remove("slug");
    let mut t = replay();
    t.add(key("inv", &app_path), json(200, by_name.clone()));
    f.swap.set(t);
    confirm(&app.clone_url).unwrap();
    by_name["full_name"] = "acme-corp/app".into();
    let mut t = replay();
    t.add(key("inv", &app_path), json(200, by_name.clone()));
    f.swap.set(t);
    assert!(confirm(&app.clone_url).is_err(), "full name names another");
    // Neither names the workspace: refused (fail closed).
    by_name.as_object_mut().unwrap().remove("full_name");
    let mut t = replay();
    t.add(key("inv", &app_path), json(200, by_name));
    f.swap.set(t);
    assert!(confirm(&app.clone_url).is_err(), "no workspace slug");
    // A full name with no owner part is a mismatch, not an absent name,
    // even with a matching workspace reference (review item 3).
    let mut malformed = row.clone();
    malformed["full_name"] = "app".into();
    let mut t = replay();
    t.add(key("inv", &app_path), json(200, malformed));
    f.swap.set(t);
    assert!(confirm(&app.clone_url).is_err(), "full name without owner");
    // The operator's message names the configured slug (item 4).
    let mut t = replay();
    t.add(key("inv", &app_path), json(200, ws_renamed));
    f.swap.set(t);
    let e = confirm(&app.clone_url).unwrap_err();
    assert!(e.to_string().contains("\"acme\""), "{e}");
    // Another host's repo: refused.
    let mut foreign = app.clone();
    foreign.key = RepoKey::new(HostId::new("other").unwrap(), hid("app"));
    assert_eq!(
        class(block_on(f.host.confirm_git_location(
            &f.inv,
            &foreign,
            &app.clone_url
        ))),
        ErrorClass::Protocol
    );
}

/// R96: Bitbucket counts its REST allowance per account. Two API tokens of
/// one account, with different secrets, are one allowance: after their
/// credential checks name the same account both charge one `rest` bucket,
/// the strictest. A token of another account keeps its own.
#[test]
fn tokens_of_one_account_share_one_rest_bucket() {
    use lanternfish_scm::host::Op;
    use std::collections::BTreeSet;
    let mut t = replay();
    let same = serde_json::json!({"uuid": uuid_of("accounts", "sync")});
    for who in ["perms", "hooks"] {
        t.add(key(who, "/2.0/user"), json(200, same.clone()));
    }
    let f = fx_with(t, cfg());
    let rest = |f: &Fx, op: Op| f.host.cost(&op).0[0].0.0.clone();
    // Before any check the account is unknown: three secrets, three buckets.
    assert_eq!(rest(&f, Op::SyncPermsRepo), "rest:perms");
    assert_eq!(rest(&f, Op::ListRepos), "rest:inv");
    assert_eq!(f.host.cost(&Op::Subscribe).0[0].0.0, "hooks-mgmt:hooks");
    let r = block_on(
        f.host
            .validate_credential(&record(&f, "perms", CredKind::ApiToken)),
    )
    .unwrap();
    assert!(r.accepted, "{r:?}");
    assert!(!r.warnings.iter().any(|w| w.contains("one REST allowance")));
    assert_eq!(rest(&f, Op::SyncPermsRepo), "rest:perms");
    let r = block_on(
        f.host
            .validate_credential(&record(&f, "hooks", CredKind::ApiToken)),
    )
    .unwrap();
    assert!(r.accepted, "{r:?}");
    assert!(
        r.warnings.iter().any(|w| w.contains("one REST allowance")),
        "{r:?}"
    );
    // It names the other token's role, not the checked token's own.
    assert!(
        r.warnings
            .iter()
            .any(|w| w.contains("[Perms] token") && !w.contains("Hooks")),
        "{r:?}"
    );
    // The perms identity's `rest` window may be configured above 1000/h, so
    // the shared bucket is the other identity's.
    assert_eq!(rest(&f, Op::SyncPermsRepo), "rest:hooks");
    // The access-token inventory identity has no account: its own bucket.
    assert_eq!(rest(&f, Op::ListRepos), "rest:inv");
    // Every charged bucket is still one the budget has.
    let names: BTreeSet<String> = f
        .host
        .default_buckets()
        .into_iter()
        .map(|b| b.id.0)
        .collect();
    assert!(names.contains("rest:hooks"));
    // Hooks management is a different endpoint family, not merged.
    assert_eq!(f.host.cost(&Op::Subscribe).0[0].0.0, "hooks-mgmt:hooks");
}

/// R96 with R87's caps: when the hooks identity is the merge target, the
/// shared bucket is its documented 1000/h (800 at the 80 % target), never
/// the perms identity's configured, higher limit.
#[test]
fn shared_account_bucket_ignores_a_raised_perms_limit() {
    use lanternfish_scm::cost::BucketKind;
    use lanternfish_scm::host::Op;
    let mut t = replay();
    let same = serde_json::json!({"uuid": uuid_of("accounts", "sync")});
    for who in ["perms", "hooks"] {
        t.add(key(who, "/2.0/user"), json(200, same.clone()));
    }
    let f = fx_with(
        t,
        BbcConfig {
            perms_rest_per_hour: Some(5000.0),
            ..cfg()
        },
    );
    let limit = |f: &Fx, id: &str| match f
        .host
        .default_buckets()
        .into_iter()
        .find(|b| b.id.0 == id)
        .unwrap_or_else(|| panic!("no bucket {id}"))
        .kind
    {
        BucketKind::Window { limit, .. } => limit,
        k => panic!("{k:?}"),
    };
    assert_eq!(limit(&f, "rest:perms"), 4000.0);
    for who in ["perms", "hooks"] {
        let r = block_on(
            f.host
                .validate_credential(&record(&f, who, CredKind::ApiToken)),
        )
        .unwrap();
        assert!(r.accepted, "{r:?}");
    }
    let charged = f.host.cost(&Op::SyncPermsRepo).0[0].0.clone();
    assert_eq!(charged.0, "rest:hooks");
    assert_eq!(limit(&f, &charged.0), 800.0);
}

/// R96 review M1: all three sync tokens are API tokens of one account (the
/// daemon's setup with a dedicated admin account). The inventory's bucket
/// is the merge target in either check order, because the first round's
/// listing and reconciles charge it before the first check, and its
/// throttles are persisted under it.
#[test]
fn three_tokens_of_one_account_merge_into_the_inventory_bucket() {
    use lanternfish_scm::cost::BucketKind;
    use lanternfish_scm::host::Op;
    let account = serde_json::json!({"uuid": uuid_of("accounts", "sync")});
    for order in [
        ["perms", "inv", "hooks"],
        ["hooks", "inv", "perms"],
        ["inv", "hooks", "perms"],
    ] {
        let mut t = replay();
        for who in ["perms", "inv", "hooks"] {
            t.add(key(who, "/2.0/user"), json(200, account.clone()));
        }
        let f = fx_build(t, cfg(), BbcCred::ApiToken);
        let bucket = |f: &Fx, op: Op| f.host.cost(&op).0[0].0.0.clone();
        // The live budget is built once, before any check.
        let defined: std::collections::BTreeSet<String> = f
            .host
            .default_buckets()
            .into_iter()
            .map(|b| b.id.0)
            .collect();
        for who in order {
            // The inventory token's later calls are not all recorded; the
            // account is read before they are made.
            let _ = block_on(
                f.host
                    .validate_credential(&record(&f, who, CredKind::ApiToken)),
            );
        }
        for op in [
            Op::ListRepos,
            Op::GetRepo,
            Op::SyncPermsRepo,
            Op::Advertise,
            Op::Subscribe,
            Op::ValidateCredential,
        ] {
            for (b, _) in f.host.cost(&op).0 {
                assert!(
                    defined.contains(&b.0) || b.0 == "git-concurrency",
                    "{op:?} charges {b}, which the live budget lacks"
                );
            }
        }
        assert_eq!(bucket(&f, Op::ListRepos), "rest:inv", "{order:?}");
        assert_eq!(bucket(&f, Op::SyncPermsRepo), "rest:inv", "{order:?}");
        // Hooks management is another endpoint family, and keeps its own.
        assert_eq!(bucket(&f, Op::Subscribe), "hooks-mgmt:hooks");
        let limit = f
            .host
            .default_buckets()
            .into_iter()
            .find(|b| b.id.0 == "rest:inv")
            .map(|b| b.kind);
        assert!(
            matches!(limit, Some(BucketKind::Window { limit, .. }) if limit == 800.0),
            "{limit:?}"
        );
    }
}

/// R96 review L1: a delegated user's token is never grouped, even when it
/// answers `/2.0/user` with the sync account's uuid. Its identity has no
/// `rest` bucket, so grouping it would make a charge an unknown-bucket
/// error.
#[test]
fn delegated_user_tokens_are_never_grouped() {
    use lanternfish_scm::host::Op;
    let account = serde_json::json!({"uuid": uuid_of("accounts", "sync")});
    let mut t = replay();
    for who in ["perms", "alice"] {
        t.add(key(who, "/2.0/user"), json(200, account.clone()));
    }
    let f = fx_with(t, cfg());
    let before = f.host.cost(&Op::SyncPermsRepo).0[0].0.0.clone();
    assert_eq!(before, "rest:perms");
    let r = block_on(
        f.host
            .validate_credential(&record(&f, "perms", CredKind::ApiToken)),
    )
    .unwrap();
    assert!(r.accepted, "{r:?}");
    let mut rec = record(&f, "alice", CredKind::OAuth);
    rec.id = IdentityId("user-alice".into());
    rec.role = IdentityRole::User;
    rec.scopes = vec!["repository".into()];
    rec.expires_at = None;
    let _ = block_on(f.host.validate_credential(&rec));
    assert_eq!(f.host.cost(&Op::SyncPermsRepo).0[0].0.0, before);
    let names: std::collections::BTreeSet<String> = f
        .host
        .default_buckets()
        .into_iter()
        .map(|b| b.id.0)
        .collect();
    assert!(names.contains(&before));
}

/// R112 (audit A9): Bitbucket Cloud's 429 carries no usable reset time, so
/// the adapter backs off 60 s, doubling to 15 min per bucket, and the first
/// success on that bucket starts again at 60 s. Another bucket keeps its
/// own step (review L1).
#[test]
fn a_headerless_429_backs_off_doubling_and_a_success_resets() {
    let throttled = || {
        let mut t = replay();
        t.add(
            key("inv", &acme_path(1)),
            json(
                429,
                serde_json::json!({"type": "error", "error": {"message": "Rate limit exceeded"}}),
            ),
        );
        Arc::new(t)
    };
    let f = fx_with(replay(), cfg());
    let retry = |f: &Fx| match list(f) {
        Err(HostError::Throttled { retry_after, .. }) => retry_after.map(|d| d.as_secs()),
        other => panic!("{other:?}"),
    };
    *f.swap.cur.lock().unwrap() = throttled();
    let steps: Vec<_> = (0..6).map(|_| retry(&f)).collect();
    assert_eq!(steps, [60, 120, 240, 480, 900, 900].map(Some).to_vec());
    let drained: Vec<_> = f
        .host
        .drain_throttle()
        .into_iter()
        .map(|(_, d)| d.map(|d| d.as_secs()))
        .collect();
    assert_eq!(drained, steps);
    // A success on the bucket resets it.
    *f.swap.cur.lock().unwrap() = Arc::new(replay());
    list(&f).unwrap();
    *f.swap.cur.lock().unwrap() = throttled();
    assert_eq!(retry(&f), Some(60));
    // Review L1: a success on another bucket (the perms token's sweep)
    // leaves this bucket's step where it was.
    assert_eq!(retry(&f), Some(120));
    *f.swap.cur.lock().unwrap() = Arc::new(replay());
    acme_sweep(&f).unwrap();
    *f.swap.cur.lock().unwrap() = throttled();
    assert_eq!(retry(&f), Some(240), "another bucket's success reset it");
}

/// R112 review L6: with one token, the permission endpoints and the
/// repository reads share a bucket, and the permission endpoint may have
/// its own limit. A success from another endpoint class on that bucket
/// leaves the permission endpoints' step where it was.
#[test]
fn a_success_on_another_endpoint_class_keeps_the_step() {
    let throttled = || {
        let mut t = replay();
        t.add(
            key("perms", &perm_path("acme", 1)),
            json(
                429,
                serde_json::json!({"type": "error", "error": {"message": "Rate limit exceeded"}}),
            ),
        );
        Arc::new(t)
    };
    let f = fx_with(replay(), cfg());
    let retry = |f: &Fx| match acme_sweep(f) {
        Err(HostError::Throttled { retry_after, .. }) => retry_after.map(|d| d.as_secs()),
        other => panic!("{other:?}"),
    };
    *f.swap.cur.lock().unwrap() = throttled();
    assert_eq!(retry(&f), Some(60));
    assert_eq!(retry(&f), Some(120));
    // The perms token's credential check: `/2.0/user` and its workspace
    // list answer 200 on the same bucket (repository-class calls); the
    // permission endpoint answers 403, which returns before any reset.
    let mut t = replay();
    for ws in ["acme", "beta"] {
        t.add(
            key(
                "perms",
                &format!(
                    "/2.0/workspaces/{}/permissions/repositories?pagelen=1&page=1",
                    enc(&uuid_of("workspaces", ws))
                ),
            ),
            json(
                403,
                serde_json::json!({"type": "error", "error": {"message": "forbidden"}}),
            ),
        );
    }
    *f.swap.cur.lock().unwrap() = Arc::new(t);
    let r = block_on(
        f.host
            .validate_credential(&record(&f, "perms", CredKind::ApiToken)),
    )
    .unwrap();
    assert!(
        r.rejections
            .iter()
            .any(|x| x.contains("cannot read the repository permissions")),
        "the check reached the permission endpoint: {r:?}"
    );
    assert!(
        f.swap
            .cur
            .lock()
            .unwrap()
            .log()
            .iter()
            .any(|q| q.path_and_query == "/2.0/user"),
        "/2.0/user was asked"
    );
    *f.swap.cur.lock().unwrap() = throttled();
    assert_eq!(
        retry(&f),
        Some(240),
        "a repository-class success reset the permission step"
    );
}

/// R112 (audit A7): every REST call the adapter sends is counted on its
/// bucket, the workspace uuid lookup and every listing page included, so a
/// caller can meter what it sent.
#[test]
fn every_rest_call_sent_is_counted() {
    let f = fx_with(replay(), cfg());
    let before = f.host.calls_sent(&BucketId("rest:inv".into()));
    list(&f).unwrap();
    let sent = f.swap.cur.lock().unwrap().log().len() as u64;
    assert!(sent > 1, "a multi-page listing");
    assert_eq!(
        f.host.calls_sent(&BucketId("rest:inv".into())) - before,
        sent
    );
}

// ---- R111 (audit A6): a net-zero shift between pages -----------------------

/// The recorded body of one fixture exchange.
fn body_of(path: &str, sudo: &str) -> serde_json::Value {
    stand()["exchanges"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"] == path && e["sudo"] == sudo)
        .unwrap_or_else(|| panic!("no exchange {sudo} {path}"))["body"]
        .clone()
}

/// `body` with its rows replaced (`size`, `page` and `next` kept): the
/// same page of the same listing after the host's state changed.
fn with_values(mut body: serde_json::Value, rows: &[serde_json::Value]) -> Response {
    body["values"] = serde_json::json!(rows);
    json(200, body)
}

/// A repo row of acme that the fixture does not have: `name`, uuid `uuid`.
fn new_repo_row(like: &serde_json::Value, uuid: &str, name: &str) -> serde_json::Value {
    let mut r = like.clone();
    r["uuid"] = uuid.into();
    r["slug"] = name.into();
    if r.get("name").is_some() {
        r["name"] = name.into();
    }
    r["full_name"] = format!("acme/{name}").into();
    r
}

/// A6. Between two pages one row before the cursor is removed and one
/// after it is added: `size` is unchanged and the rows counted still
/// equal it, but the first row of the next page moved onto the page
/// already read and is never returned. The listing must fail (retry),
/// never come back one row short: for inventory, the bulk permission
/// sweep (a missing read grant), and a user's own listing (a missing
/// private repo is deny evidence).
#[test]
fn a_net_zero_shift_fails_the_inventory_listing() {
    // Inventory: acme is [app, lib | tools], size 3. Then app is deleted
    // and `fresh` created: [lib, tools | fresh], still size 3. Page 1 is
    // read before the change, page 2 after: `tools` would be skipped.
    let a1 = body_of(&acme_path(1), "inv");
    let a2 = body_of(&acme_path(2), "inv");
    let (app, lib, tools) = (
        a1["values"][0].clone(),
        a1["values"][1].clone(),
        a2["values"][0].clone(),
    );
    let fresh = new_repo_row(&tools, "{d0000000-0000-4000-8000-0000000000f1}", "fresh");
    assert_eq!(app["slug"], "app");
    let mut b = replay();
    b.add(
        key("inv", &acme_path(1)),
        with_values(a1.clone(), &[lib.clone(), tools.clone()]),
    );
    b.add(key("inv", &acme_path(2)), with_values(a2.clone(), &[fresh]));
    let f = fx();
    let b = f.swap.after(&acme_path(1), b);
    match list(&f) {
        Err(e) => assert_eq!(e.class(), ErrorClass::Transient, "{e}"),
        Ok(repos) => panic!(
            "inventory came back short: {:?}",
            repos.iter().map(|m| m.repo_id.clone()).collect::<Vec<_>>()
        ),
    }
    assert!(b.misses().is_empty(), "{:?}", b.misses());
}

/// A6, the bulk sweep (a lost read grant).
#[test]
fn a_net_zero_shift_fails_the_bulk_sweep() {
    // The bulk sweep: acme's rows are [r0, r1 | r2, r3 | r4], size 5.
    // Then r0 is revoked and a grant on a new repo appended: [r1, r2 |
    // r3, r4 | r5]. Read across the change, r2 (a read grant) is lost.
    let (p1, p2, p3) = (
        perm_path("acme", 1),
        perm_path("acme", 2),
        perm_path("acme", 3),
    );
    let (s1, s2, s3) = (
        body_of(&p1, "perms"),
        body_of(&p2, "perms"),
        body_of(&p3, "perms"),
    );
    let rows: Vec<serde_json::Value> = [&s1, &s2, &s3]
        .iter()
        .flat_map(|b| b["values"].as_array().unwrap().clone())
        .collect();
    assert_eq!(rows.len(), 5);
    let mut r5 = perm_row("app", "acme", "alice", "read");
    r5["repository"]["uuid"] = "{d0000000-0000-4000-8000-0000000000f2}".into();
    let shifted: Vec<serde_json::Value> = rows[1..].iter().cloned().chain([r5]).collect();
    let mut b = replay();
    b.add(key("perms", &p1), with_values(s1.clone(), &shifted[0..2]));
    b.add(key("perms", &p2), with_values(s2.clone(), &shifted[2..4]));
    b.add(key("perms", &p3), with_values(s3.clone(), &shifted[4..5]));
    let f = fx();
    list(&f).unwrap();
    let b = f.swap.after(&p1, b);
    match acme_sweep(&f) {
        Err(e) => assert_eq!(e.class(), ErrorClass::Transient, "{e}"),
        Ok(_) => panic!("the sweep committed a listing one grant short"),
    }
    assert!(b.misses().is_empty(), "{:?}", b.misses());
}

/// A6, a user's own listing (a lost private repo is deny evidence).
#[test]
fn a_net_zero_shift_fails_a_user_listing() {
    // A user's own listing: alice's private acme repos are [app, x1 |
    // x2], size 3; then app is unshared and x3 shared: [x1, x2 | x3].
    let up = |page: u64| {
        format!(
            "/2.0/repositories/{}?q=is_private%3Dtrue&pagelen=2&sort=created_on&page={page}",
            enc(&uuid_of("workspaces", "acme"))
        )
    };
    let next = format!(
        "{API}/2.0/repositories/{}?q=is_private%3Dtrue&pagelen=2&sort=created_on&page=2",
        uuid_of("workspaces", "acme")
    );
    let alice_app = body_of(&up(1), "alice")["values"][0].clone();
    let x = |n: u8| {
        new_repo_row(
            &alice_app,
            &format!("{{d0000000-0000-4000-8000-0000000000e{n}}}"),
            &format!("x{n}"),
        )
    };
    let page = |n: u64, rows: Vec<serde_json::Value>| {
        let mut v = serde_json::json!({"pagelen": 2, "size": 3, "page": n, "values": rows});
        if n == 1 {
            v["next"] = next.clone().into();
        }
        json(200, v)
    };
    let mut a = replay();
    a.add(key("alice", &up(1)), page(1, vec![alice_app.clone(), x(1)]));
    a.add(key("alice", &up(2)), page(2, vec![x(2)]));
    let mut b = replay();
    b.add(key("alice", &up(1)), page(1, vec![x(1), x(2)]));
    b.add(key("alice", &up(2)), page(2, vec![x(3)]));
    let f = fx_with(a, cfg());
    list(&f).unwrap();
    let b = f.swap.after(&up(1), b);
    match block_on(f.host.sync_perms_user(&handle(&f, "alice"))) {
        Err(e) => assert_eq!(e.class(), ErrorClass::Transient, "{e}"),
        Ok(s) => panic!(
            "alice's listing came back short (complete: {}): {:?}",
            s.complete,
            s.grants
                .iter()
                .map(|g| g.unit.repo().repo.as_str().to_string())
                .collect::<Vec<_>>()
        ),
    }
    assert!(b.misses().is_empty(), "{:?}", b.misses());
}

/// A6: a listing that held still still succeeds, and the check costs
/// one re-read per page boundary, each asked of the gate (metered like
/// any page). acme's sweep has 3 pages: 1, 2, 1 again, 3, 2 again.
#[test]
fn a_stable_listing_rereads_each_boundary_through_the_gate() {
    let f = fx();
    list(&f).unwrap();
    let before = f.swap.current().log().len();
    let mut asked = 0;
    let mut gate = || {
        asked += 1;
        Ok(())
    };
    let sweep = block_on(f.host.sweep_perms_metered(&f.perms, 0, &mut gate)).unwrap();
    assert_eq!(sweep.snapshots.len(), 3);
    let pages: Vec<String> = f.swap.current().log()[before..]
        .iter()
        .map(|r| r.path_and_query.clone())
        .collect();
    let p = |n| perm_path("acme", n);
    assert_eq!(pages, vec![p(1), p(2), p(1), p(3), p(2)]);
    assert_eq!(asked, 5, "every re-read is charged");
    // A one-page listing needs none (beta).
    let before = f.swap.current().log().len();
    block_on(f.host.sweep_perms(&f.perms, 1)).unwrap();
    assert_eq!(f.swap.current().log().len() - before, 1);
}

// ---- R111 review M1, M2, L4 --------------------------------------------

/// The per-repo permission path of acme's `app`, page `n`.
fn app_perm_path(n: u64) -> String {
    format!(
        "/2.0/workspaces/{}/permissions/repositories/{}?pagelen=2&page={n}",
        enc(&uuid_of("workspaces", "acme")),
        enc(&uuid_of("repos", "app"))
    )
}

/// Fail `Transient`, never come back with a listing.
fn must_be_transient<T>(r: Result<T, HostError>, what: &str) {
    match r {
        Err(e) => assert_eq!(e.class(), ErrorClass::Transient, "{what}: {e}"),
        Ok(_) => panic!("{what}: a listing that repeated a row was accepted (a row is missing)"),
    }
}

/// M1. With tied sort keys the host may order tied rows differently for
/// two page requests, so page 2 repeats a row of page 1 and another is
/// never returned. Nothing changed: `size` holds, the rows counted equal
/// it, and page 1 reads the same again, so only the repeat shows it. Once
/// the count equals `size`, a repeated row means a missing one: each
/// listing must fail `Transient`, never fold the repeat away.
#[test]
fn a_repeated_row_fails_the_inventory_listing() {
    // acme is [app, lib | tools], size 3; page 2 answers [lib]: tools lost.
    let a1 = body_of(&acme_path(1), "inv");
    let a2 = body_of(&acme_path(2), "inv");
    let lib = a1["values"][1].clone();
    let mut t = replay();
    t.add(key("inv", &acme_path(2)), with_values(a2, &[lib]));
    must_be_transient(list(&fx_with(t, cfg())), "inventory");
}

/// M1, the bulk sweep: app's reader rows all tie on `repository.created_on`.
#[test]
fn a_repeated_row_fails_the_bulk_sweep() {
    // [app/1, app/3 | app/4, app/5 | lib/6]; page 2 answers [app/1, app/5]:
    // app/4's read grant is lost.
    let (p1, p2) = (perm_path("acme", 1), perm_path("acme", 2));
    let (s1, s2) = (body_of(&p1, "perms"), body_of(&p2, "perms"));
    let rows = [s1["values"][0].clone(), s2["values"][1].clone()];
    let mut t = replay();
    t.add(key("perms", &p2), with_values(s2.clone(), &rows));
    let f = fx_with(t, cfg());
    list(&f).unwrap();
    must_be_transient(acme_sweep(&f), "bulk sweep");
}

/// M1, the per-repo sync (no `sort` at all).
#[test]
fn a_repeated_row_fails_the_per_repo_sync() {
    // app's rows are [1, 3 | 4]; page 2 answers [3]: 4 is lost.
    let (b1, b2) = (
        body_of(&app_perm_path(1), "perms"),
        body_of(&app_perm_path(2), "perms"),
    );
    let mut t = replay();
    t.add(
        key("perms", &app_perm_path(2)),
        with_values(b2, &[b1["values"][1].clone()]),
    );
    let f = fx_with(t, cfg());
    list(&f).unwrap();
    must_be_transient(
        block_on(f.host.sync_perms_repo(&f.perms, &hid("app"))),
        "per-repo sync",
    );
}

/// M1, a user's own listing (a missing private repo is deny evidence).
#[test]
fn a_repeated_row_fails_a_user_listing() {
    // alice's private acme repos are [x1, app | x2], size 3; page 2
    // answers [x1]: x2 is lost, and with it nothing would say so.
    let up = |page: u64| {
        format!(
            "/2.0/repositories/{}?q=is_private%3Dtrue&pagelen=2&sort=created_on&page={page}",
            enc(&uuid_of("workspaces", "acme"))
        )
    };
    let next = format!(
        "{API}/2.0/repositories/{}?q=is_private%3Dtrue&pagelen=2&sort=created_on&page=2",
        uuid_of("workspaces", "acme")
    );
    let app = body_of(&up(1), "alice")["values"][0].clone();
    let x1 = new_repo_row(&app, "{d0000000-0000-4000-8000-0000000000e1}", "x1");
    let page = |n: u64, rows: Vec<serde_json::Value>| {
        let mut v = serde_json::json!({"pagelen": 2, "size": 3, "page": n, "values": rows});
        if n == 1 {
            v["next"] = next.clone().into();
        }
        json(200, v)
    };
    let mut t = replay();
    t.add(key("alice", &up(1)), page(1, vec![x1.clone(), app]));
    t.add(key("alice", &up(2)), page(2, vec![x1]));
    let f = fx_with(t, cfg());
    list(&f).unwrap();
    must_be_transient(
        block_on(f.host.sync_perms_user(&handle(&f, "alice"))),
        "user listing",
    );
}

/// M2. A row edited in place between page 1's read and its re-read (a
/// push moves `updated_on` and the byte `size`) shifts nothing: the rows
/// and their order are the same, so the listing must succeed. Only the
/// sequence of row identities and `size` decide a shift.
#[test]
fn an_edited_row_does_not_fail_the_inventory_listing() {
    let a1 = body_of(&acme_path(1), "inv");
    let mut edited = a1["values"].as_array().unwrap().clone();
    edited[0]["updated_on"] = "2026-12-11T00:00:00.000000+00:00".into();
    edited[0]["size"] = 123_456.into();
    let mut b = replay();
    b.add(key("inv", &acme_path(1)), with_values(a1, &edited));
    let f = fx();
    let b = f.swap.after(&acme_path(1), b);
    let repos = list(&f).expect("an in-place edit is not a shift");
    assert_eq!(repos.len(), list(&fx()).unwrap().len());
    assert!(b.misses().is_empty(), "{:?}", b.misses());
}

/// M2, the sweep: a permission changed in place on page 1 (read to write)
/// is not a shift either.
#[test]
fn an_edited_row_does_not_fail_the_bulk_sweep() {
    let p1 = perm_path("acme", 1);
    let s1 = body_of(&p1, "perms");
    let mut edited = s1["values"].as_array().unwrap().clone();
    edited[0]["permission"] = if edited[0]["permission"] == "write" {
        "admin".into()
    } else {
        "write".into()
    };
    let mut b = replay();
    b.add(key("perms", &p1), with_values(s1, &edited));
    let f = fx();
    list(&f).unwrap();
    let b = f.swap.after(&p1, b);
    assert_eq!(
        acme_sweep(&f)
            .expect("an in-place edit is not a shift")
            .len(),
        3
    );
    assert!(b.misses().is_empty(), "{:?}", b.misses());
}

/// L4. A shift at the second boundary of acme's three-page sweep: after
/// page 2 is read, app/5 (on page 2) is revoked and a new grant appended,
/// [app/1, app/3 | app/4, lib/6 | new]. Page 1 reads the same again; page
/// 3 answers [new] and lib/6 is lost unless page 2's re-read catches it.
#[test]
fn a_shift_at_the_second_boundary_fails_the_bulk_sweep() {
    let (p2, p3) = (perm_path("acme", 2), perm_path("acme", 3));
    let (s2, s3) = (body_of(&p2, "perms"), body_of(&p3, "perms"));
    let lib6 = s3["values"][0].clone();
    let mut new = perm_row("app", "acme", "alice", "read");
    new["repository"]["uuid"] = "{d0000000-0000-4000-8000-0000000000f3}".into();
    let mut b = replay();
    b.add(
        key("perms", &p2),
        with_values(s2.clone(), &[s2["values"][0].clone(), lib6]),
    );
    b.add(key("perms", &p3), with_values(s3, &[new]));
    let f = fx();
    list(&f).unwrap();
    let b = f.swap.after(&p2, b);
    must_be_transient(acme_sweep(&f), "second boundary");
    assert!(b.misses().is_empty(), "{:?}", b.misses());
}

/// L4. A net-zero shift in the per-repo sync: after page 1, app/1 is
/// revoked and carol granted, [app/3, app/4 | carol]: app/4 is lost
/// unless page 1's re-read catches it.
#[test]
fn a_net_zero_shift_fails_the_per_repo_sync() {
    let (b1, b2) = (
        body_of(&app_perm_path(1), "perms"),
        body_of(&app_perm_path(2), "perms"),
    );
    let (r3, r4) = (b1["values"][1].clone(), b2["values"][0].clone());
    let mut r5 = r4.clone();
    r5["user"]["uuid"] = uuid_of("accounts", "carol").into();
    let mut b = replay();
    b.add(key("perms", &app_perm_path(1)), with_values(b1, &[r3, r4]));
    b.add(key("perms", &app_perm_path(2)), with_values(b2, &[r5]));
    let f = fx();
    list(&f).unwrap();
    let b = f.swap.after(&app_perm_path(1), b);
    must_be_transient(
        block_on(f.host.sync_perms_repo(&f.perms, &hid("app"))),
        "per-repo shift",
    );
    assert!(b.misses().is_empty(), "{:?}", b.misses());
}

// ---- R119: the sweep's size at intake ------------------------------------

/// The `pagelen=1` page of workspace `ws`'s effective-permission listing.
fn size_path(ws: &str) -> String {
    format!(
        "/2.0/workspaces/{}/permissions/repositories?pagelen=1&page=1",
        enc(&uuid_of("workspaces", ws))
    )
}

/// R119: one call, asked of the gate, reads the listing's `size`.
#[test]
fn sweep_rows_reads_size_in_one_gated_call() {
    let mut body = body_of(&size_path("acme"), "perms");
    body["size"] = 9_900.into();
    body["next"] = format!("{API}{}", size_path("acme").replace("page=1", "page=2")).into();
    let mut t = replay();
    t.add(key("perms", &size_path("acme")), json(200, body));
    let f = fx_with(t, cfg());
    list(&f).unwrap();
    let before = f.swap.current().log().len();
    let mut asked = 0;
    let mut gate = || {
        asked += 1;
        Ok(())
    };
    let rows = block_on(f.host.sweep_rows(&f.perms, 0, &mut gate)).unwrap();
    assert_eq!(rows, Some(9_900));
    let sent: Vec<String> = f.swap.current().log()[before..]
        .iter()
        .map(|r| r.path_and_query.clone())
        .collect();
    assert_eq!(sent, vec![size_path("acme")]);
    assert_eq!(asked, 1, "the call is charged");
}

/// R119: no `size` (the stand's own page, as the vendor documents it) is
/// `None`, never a count of the one row returned. A refused gate sends
/// nothing, and the inventory role may not ask.
#[test]
fn sweep_rows_without_size_is_unknown() {
    let f = fx();
    list(&f).unwrap();
    let rows = block_on(f.host.sweep_rows(&f.perms, 1, &mut || Ok(()))).unwrap();
    assert_eq!(rows, None);
    let before = f.swap.current().log().len();
    let mut refuse = || {
        Err(HostError::Throttled {
            retry_after: None,
            bucket: BucketId("budget".into()),
        })
    };
    assert_eq!(
        class(block_on(f.host.sweep_rows(&f.perms, 0, &mut refuse))),
        ErrorClass::Throttled
    );
    assert_eq!(f.swap.current().log().len(), before, "nothing sent");
    assert_eq!(
        class(block_on(f.host.sweep_rows(&f.inv, 0, &mut || Ok(())))),
        ErrorClass::CredentialFailure
    );
}

/// R119: the sweep's own first page carries the listing's `size` (live,
/// R73 B5), so the daemon can size the sweep every round at no extra
/// call, even when the sweep stops later (here the gate refuses page 2).
#[test]
fn a_sweep_keeps_its_first_pages_size() {
    let f = fx();
    list(&f).unwrap();
    let mut n = 0;
    let mut gate = || {
        n += 1;
        if n > 1 {
            Err(HostError::Throttled {
                retry_after: None,
                bucket: BucketId("budget".into()),
            })
        } else {
            Ok(())
        }
    };
    assert!(block_on(f.host.sweep_perms_metered(&f.perms, 0, &mut gate)).is_err());
    assert_eq!(
        f.host.take_sweep_size(0),
        Some(5),
        "acme's listing has 5 rows"
    );
    assert_eq!(f.host.take_sweep_size(0), None, "taken once");
    block_on(f.host.sweep_perms(&f.perms, 1)).unwrap();
    assert_eq!(f.host.take_sweep_size(1), Some(1));
}

/// R119: a completed listing records its calls (pages and R111 re-reads),
/// the inventory's share of a bucket the sweep shares.
#[test]
fn a_completed_listing_records_its_calls() {
    let f = fx();
    assert_eq!(f.host.last_listing_calls(), None);
    let before = f.swap.current().log().len();
    list(&f).unwrap();
    let calls = f.swap.current().log()[before..]
        .iter()
        .filter(|r| {
            r.path_and_query.starts_with("/2.0/repositories/%7B")
                && r.path_and_query.contains("sort=created_on")
        })
        .count() as u64;
    assert!(calls >= 2, "{calls}");
    assert_eq!(f.host.last_listing_calls(), Some(calls));
}

/// R110 review LOW-2: a listing that skipped a workspace is partial and
/// records no calls, so R119's "measured" demand never rests on it. A
/// complete listing afterwards records again.
#[test]
fn a_partial_listing_records_no_calls() {
    let mut t = replay();
    t.add(key("inv", &acme_path(2)), json(500, serde_json::json!({})));
    let f = fx_with(t, cfg());
    let mut page = None;
    let mut skipped = 0;
    loop {
        match block_on(f.host.list_repos(&f.inv, page)) {
            Ok(p) => match p.next {
                Some(n) => page = Some(n),
                None => break,
            },
            Err(_) => {
                let skip = f.host.take_listing_skip().expect("a workspace skip");
                skipped += 1;
                page = Some(skip.next.expect("beta follows acme"));
            }
        }
    }
    assert_eq!(skipped, 1);
    assert_eq!(f.host.last_listing_calls(), None);
}

/// R119 (review L2, M11): the sizing page is held to what a sweep page
/// is: `size` below the rows returned, a `size` that disagrees with the
/// next page, or no `values` at all are refused (Protocol), never a size.
#[test]
fn sweep_rows_refuses_a_page_that_contradicts_itself() {
    let next = format!("{API}{}", size_path("acme").replace("page=1", "page=2"));
    let refused = |edit: &dyn Fn(&mut serde_json::Value)| {
        let mut body = body_of(&size_path("acme"), "perms");
        edit(&mut body);
        let mut t = replay();
        t.add(key("perms", &size_path("acme")), json(200, body));
        let f = fx_with(t, cfg());
        list(&f).unwrap();
        block_on(f.host.sweep_rows(&f.perms, 0, &mut || Ok(()))).map_err(|e| e.class())
    };
    // One row returned, `size` 0.
    assert_eq!(
        refused(&|b| b["size"] = 0.into()),
        Err(ErrorClass::Protocol)
    );
    // More rows than the page holds, and no next page.
    assert_eq!(
        refused(&|b| b["size"] = 9.into()),
        Err(ErrorClass::Protocol)
    );
    // Every row on this page, and a next page.
    let n = next.clone();
    assert_eq!(
        refused(&move |b| {
            b["size"] = 1.into();
            b["next"] = n.clone().into();
        }),
        Err(ErrorClass::Protocol)
    );
    // No `values`.
    assert_eq!(
        refused(&|b| {
            b.as_object_mut().unwrap().remove("values");
        }),
        Err(ErrorClass::Protocol)
    );
    // The consistent page still reads.
    let n = next.clone();
    assert_eq!(
        refused(&move |b| {
            b["size"] = 9.into();
            b["next"] = n.clone().into();
        }),
        Ok(Some(9))
    );
}

// ---- R124 slice 2: account lookups and the member listing (§1.2, §1.3) ----

use lanternfish_scm::lookup::{AccountAnswer, AccountKind, AccountQuery, MEMBER_PAGES_MAX};

fn member(name: &str, uuid: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "workspace_membership",
        "user": {"type": "user", "uuid": uuid, "nickname": name, "display_name": format!("{name} display"), "account_id": "557058:x"},
        "workspace": {"type": "workspace", "slug": "acme", "uuid": "{a0000000-0000-4000-8000-000000000001}"}
    })
}

fn members_path(page: u64) -> String {
    format!(
        "/2.0/workspaces/{}/members?pagelen=2&page={page}",
        enc("{a0000000-0000-4000-8000-000000000001}")
    )
}

/// `pages` member pages of two rows each (the last may be short), with
/// next links on this origin unless `next_origin` says otherwise.
fn member_pages(t: &mut ReplayTransport, rows: &[(String, String)], next_origin: &str) {
    let pages: Vec<&[(String, String)]> = rows.chunks(2).collect();
    for (i, chunk) in pages.iter().enumerate() {
        let page = i as u64 + 1;
        let mut body = serde_json::json!({
            "page": page, "pagelen": 2, "size": rows.len(),
            "values": chunk.iter().map(|(n, u)| member(n, u)).collect::<Vec<_>>()
        });
        if i + 1 < pages.len() {
            body["next"] = format!("{next_origin}{}", members_path(page + 1)).into();
        }
        t.add(key("perms", &members_path(page)), json(200, body));
    }
}

fn uuid_n(n: usize) -> String {
    format!("{{f0000000-0000-4000-8000-{n:012}}}")
}

#[test]
fn bbc_lookup_by_uuid_and_no_login_lookup() {
    let alice = uuid_of("accounts", "alice");
    let mut t = replay();
    t.add(
        key("perms", &format!("/2.0/users/{}", enc(&alice))),
        json(
            200,
            serde_json::json!({"type": "user", "uuid": alice, "nickname": "alice", "display_name": "Alice A", "account_id": "557058:a"}),
        ),
    );
    let other = uuid_n(7);
    t.add(
        key("perms", &format!("/2.0/users/{}", enc(&other))),
        json(
            404,
            serde_json::json!({"type": "error", "error": {"message": "nope"}}),
        ),
    );
    let f = fx_with(t, cfg());
    let q = |q| block_on(f.host.lookup_account(&f.perms.id, &q));
    assert_eq!(
        q(AccountQuery::Id(alice.clone())).unwrap(),
        Some(AccountAnswer {
            id: alice.clone(),
            login: Some("alice".into()),
            display: Some("Alice A".into()),
            kind: AccountKind::User,
        })
    );
    assert_eq!(q(AccountQuery::Id(other)).unwrap(), None);
    let n = f.swap.current().log().len();
    assert!(q(AccountQuery::Login("alice".into())).is_err());
    assert!(q(AccountQuery::Id("{not-a-uuid}/../x".into())).is_err());
    assert_eq!(
        f.swap.current().log().len(),
        n,
        "no request for a refused query"
    );
}

#[test]
fn bbc_member_listing_is_bounded_and_guarded() {
    // Three members on two pages: the whole listing.
    let rows: Vec<(String, String)> = (1..=3).map(|i| (format!("m{i}"), uuid_n(i))).collect();
    let mut t = replay();
    member_pages(&mut t, &rows, API);
    let f = fx_with(t, cfg());
    let l = block_on(f.host.list_members(&f.perms.id, "acme")).unwrap();
    assert_eq!(l.rows.len(), 3);
    assert!(!l.more);
    assert_eq!(l.rows[0].id, uuid_n(1));
    assert_eq!(l.rows[0].login.as_deref(), Some("m1"));
    assert_eq!(l.rows[0].display.as_deref(), Some("m1 display"));
    assert_eq!(l.calls, f.host.calls_sent_total());
    // Not a configured workspace: refused before any request.
    let n = f.swap.current().log().len();
    assert!(block_on(f.host.list_members(&f.perms.id, "other")).is_err());
    assert_eq!(f.swap.current().log().len(), n);

    // More pages than the cap: the reads stop at the cap and say so.
    let many: Vec<(String, String)> = (1..=(2 * MEMBER_PAGES_MAX as usize + 3))
        .map(|i| (format!("m{i}"), uuid_n(i)))
        .collect();
    let mut t = replay();
    member_pages(&mut t, &many, API);
    let f = fx_with(t, cfg());
    let l = block_on(f.host.list_members(&f.perms.id, "acme")).unwrap();
    assert!(l.more);
    assert_eq!(l.rows.len(), 2 * MEMBER_PAGES_MAX as usize);
    let member_calls = f
        .swap
        .current()
        .log()
        .iter()
        .filter(|r| r.path_and_query.contains("/members"))
        .count();
    assert_eq!(member_calls, MEMBER_PAGES_MAX as usize);

    // A next link off this origin is refused, never followed.
    let mut t = replay();
    member_pages(&mut t, &rows, "https://evil.example.test");
    let f = fx_with(t, cfg());
    let e = block_on(f.host.list_members(&f.perms.id, "acme")).unwrap_err();
    assert_eq!(e.class(), ErrorClass::Protocol, "{e:?}");
    assert!(
        f.swap
            .current()
            .log()
            .iter()
            .all(|r| !r.path_and_query.contains("page=2")),
        "page 2 was not read"
    );

    // A next link naming another path is refused too.
    let mut t = replay();
    member_pages(&mut t, &rows, API);
    let mut body = serde_json::json!({"page": 1, "pagelen": 2, "size": 3,
        "values": [member("m1", &uuid_n(1)), member("m2", &uuid_n(2))]});
    body["next"] = format!("{API}/2.0/repositories/acme?pagelen=2&page=2").into();
    t.add(key("perms", &members_path(1)), json(200, body));
    let f = fx_with(t, cfg());
    assert_eq!(
        block_on(f.host.list_members(&f.perms.id, "acme"))
            .unwrap_err()
            .class(),
        ErrorClass::Protocol
    );
}
