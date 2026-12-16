//! GitHub adapter slices 1 and 2 against recorded-response fixtures (no
//! network, no token, no GitHub).
//!
//! `fixtures/github/stand.json` is synthesized by `fixtures/github/gen.py`;
//! it is **not a capture**. Every exchange carries a `provenance` tag:
//! `docs` (endpoint, status and fields documented by the REST reference),
//! `docs-example` (a documented literal: the by-id `link` form) or
//! `inferred` (undocumented: rate-limit 403 shapes, a narrowed token's
//! collaborator 403, an internal row's `private` value). Tests that edit an
//! exchange inline through [`Seq::once`] say which kind they model. All of
//! it is fixture-verified only.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use common::block_on;
use lanternfish_scm::cred::{CredKind, CredentialRecord, IdentityRole, SecretRef};
use lanternfish_scm::error::{ErrorClass, HostError};
use lanternfish_scm::host::{
    BoxFut, CodeHost, Delivery, Hint, Identity, PageToken, ReceiverTarget, SubHealth, SubScope,
    Subscription, UserCredHandle,
};
use lanternfish_scm::hosts::github::{
    AppKey, Clock, Deployment, GhCred, GhOrg, GhRole, GitHubConfig, GitHubHost, GitHubIdentity,
    HOOK_SIGNATURE_HEADER, InternalAudience, RepoGrants, deny_evidence, loss, query_of, verifier,
};
use lanternfish_scm::http::{
    Method, ReplayKey, ReplayTransport, Request, Response, Transport, TransportError,
};
use lanternfish_scm::model::{
    HostAccount, HostId, HostRepoId, IdentityId, LossReason, PermSnapshot, RepoEvent, RepoKey,
    RepoMeta, SnapshotScope, Subject, UnixMillis, Visibility,
};
use lanternfish_scm::readers::parse_expected;
use lanternfish_scm::receiver::{Limits, Reject, SubEntry, receive, sign_hex};

const API: &str = "https://api.github.example.test";
const GIT: &str = "https://github.example.test";
const APP_ID: &str = "Iv23liEXAMPLE";
/// 2027-01-15T08:00:00Z; the fixture's tokens expire at 09:00.
const NOW: i64 = 1_800_000_000_000;
const PKCS1: &str = include_str!("fixtures/github/test-app-key.pkcs1.pem");
const PKCS8: &str = include_str!("fixtures/github/test-app-key.pkcs8.pem");

fn stand() -> serde_json::Value {
    serde_json::from_str(include_str!("fixtures/github/stand.json")).unwrap()
}

fn jwt_at(now_ms: i64) -> String {
    AppKey::from_pem(PKCS1)
        .unwrap()
        .jwt(APP_ID, now_ms / 1000)
        .unwrap()
        .expose()
        .to_string()
}

/// The `Authorization` values the fixture knows, by label.
fn labels() -> BTreeMap<String, String> {
    let mut m = BTreeMap::from([
        ("Bearer pat-token".to_string(), "pat".to_string()),
        ("Bearer ghs_acme-token".into(), "inst-acme".into()),
        ("Bearer ghs_tools-token".into(), "inst-tools".into()),
        // A hooks-only installation token (served inline by hook tests)
        // acts as the acme installation.
        ("Bearer ghs_hooks-token".into(), "inst-acme".into()),
        ("Bearer ghu_alice-token".into(), "user-alice".into()),
        ("Bearer ghu_erin-token".into(), "user-erin".into()),
    ]);
    m.insert(format!("Bearer {}", jwt_at(NOW)), "app".into());
    m
}

fn replay() -> ReplayTransport {
    let v = stand();
    assert_eq!(v["origin"], API);
    let mut t = ReplayTransport::new(API);
    for e in v["exchanges"].as_array().unwrap() {
        assert!(
            ["docs", "docs-example", "inferred"].contains(&e["provenance"].as_str().unwrap()),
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
    for (auth, l) in labels() {
        t.label_auth(&auth, &l);
    }
    t
}

type Answer = Result<Response, TransportError>;

/// One inline answer: method, label, path, matching requests to let pass
/// first, the answer.
type Once = (Method, String, String, usize, Answer);

/// The replay, plus one-shot answers that win over it (inline edits of an
/// exchange), and a log of every request with its label. In server mode
/// the `/api/v3` prefix is stripped before the replay and added to every
/// `link`; with a ticking clock each request advances it by 1 ms (the JWT
/// is in seconds, so the fixture's JWT stays valid).
#[derive(Debug)]
struct Seq {
    inner: ReplayTransport,
    labels: BTreeMap<String, String>,
    once: Mutex<Vec<Once>>,
    log: Mutex<Vec<(String, Request)>>,
    server: bool,
    tick: Mutex<Option<Arc<AtomicI64>>>,
}

impl Seq {
    fn new() -> Self {
        Self {
            inner: replay(),
            labels: labels(),
            once: Mutex::new(Vec::new()),
            log: Mutex::new(Vec::new()),
            server: false,
            tick: Mutex::new(None),
        }
    }
    fn ticking(&self, clock: Arc<AtomicI64>) {
        *self.tick.lock().unwrap() = Some(clock);
    }
    /// Answer the next `method path` request made as `label` with `a`.
    fn once(&self, method: Method, label: &str, path: &str, a: Answer) {
        self.once_nth(method, label, path, 0, a);
    }
    /// Answer the matching request after `skip` matching ones with `a`.
    fn once_nth(&self, method: Method, label: &str, path: &str, skip: usize, a: Answer) {
        self.once
            .lock()
            .unwrap()
            .push((method, label.into(), path.into(), skip, a));
    }
    fn get(&self, label: &str, path: &str, a: Answer) {
        self.once(Method::Get, label, path, a);
    }
    fn log(&self) -> Vec<(String, Request)> {
        self.log.lock().unwrap().clone()
    }
    fn paths(&self) -> Vec<String> {
        self.log()
            .into_iter()
            .map(|(l, r)| format!("{l} {} {}", r.method.as_str(), r.path_and_query))
            .collect()
    }
    fn count(&self, needle: &str) -> usize {
        self.paths().iter().filter(|p| p.contains(needle)).count()
    }
    fn misses(&self) -> Vec<ReplayKey> {
        self.inner.misses()
    }
}

impl Transport for Seq {
    fn origin(&self) -> &str {
        API
    }
    fn send<'a>(&'a self, req: Request) -> BoxFut<'a, Answer> {
        let label = req
            .header("Authorization")
            .and_then(|v| self.labels.get(v.expose()).cloned())
            .unwrap_or_else(|| "?".into());
        if let Some(c) = self.tick.lock().unwrap().as_ref() {
            c.fetch_add(1, Ordering::SeqCst);
        }
        self.log.lock().unwrap().push((label.clone(), req.clone()));
        let mut req = req;
        if self.server {
            match req.path_and_query.strip_prefix("/api/v3") {
                Some(p) => req.path_and_query = p.to_string(),
                None => {
                    return Box::pin(std::future::ready(Err(TransportError::Refused(
                        "server path without /api/v3".into(),
                    ))));
                }
            }
        }
        let hit = {
            let mut once = self.once.lock().unwrap();
            let pos = once.iter().position(|(m, l, p, _, _)| {
                *m == req.method && *l == label && *p == req.path_and_query
            });
            match pos {
                Some(i) if once[i].3 > 0 => {
                    once[i].3 -= 1;
                    None
                }
                Some(i) => Some(once.remove(i).4),
                None => None,
            }
        };
        let a = match hit {
            Some(a) => a,
            None => common::block_on(self.inner.send(req)),
        };
        let server = self.server;
        Box::pin(std::future::ready(a.map(|mut r| {
            if server {
                for (k, v) in r.headers.iter_mut() {
                    if k.eq_ignore_ascii_case("link") {
                        *v = v.replace(&format!("{API}/"), &format!("{API}/api/v3/"));
                    }
                }
            }
            r
        })))
    }
}

fn json(code: u16, v: serde_json::Value) -> Answer {
    Ok(Response {
        status: code,
        headers: vec![],
        body: serde_json::to_vec(&v).unwrap(),
    })
}

fn with_headers(code: u16, h: &[(&str, &str)], v: serde_json::Value) -> Answer {
    Ok(Response {
        status: code,
        headers: h
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        body: serde_json::to_vec(&v).unwrap(),
    })
}

/// The three rate-limit markers of a 403 (F53, inferred shapes) and a 429.
fn rate_limited_answers() -> Vec<(&'static str, Answer)> {
    let reset = (NOW / 1000 + 300).to_string();
    vec![
        (
            "403 retry-after",
            with_headers(
                403,
                &[("retry-after", "60")],
                serde_json::json!({"message": "You have exceeded a secondary rate limit."}),
            ),
        ),
        (
            "403 remaining 0",
            with_headers(
                403,
                &[
                    ("x-ratelimit-remaining", "0"),
                    ("x-ratelimit-reset", Box::leak(reset.into_boxed_str())),
                ],
                serde_json::json!({"message": "Forbidden"}),
            ),
        ),
        (
            "403 message",
            json(
                403,
                serde_json::json!({"message": "API rate limit exceeded for installation ID 501."}),
            ),
        ),
        (
            "429",
            json(429, serde_json::json!({"message": "Too Many Requests"})),
        ),
    ]
}

fn org(login: &str, id: u64) -> GhOrg {
    GhOrg {
        login: login.into(),
        id,
    }
}

fn cfg() -> GitHubConfig {
    GitHubConfig {
        orgs: vec![org("acme", 100), org("tools", 200)],
        git_base: GIT.into(),
        per_page: 2,
        ..GitHubConfig::default()
    }
}

struct Fx {
    _dir: tempfile::TempDir,
    t: Arc<Seq>,
    host: GitHubHost,
    id: Identity,
    clock: Arc<AtomicI64>,
    secret: SecretRef,
    kind: CredKind,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    App,
    Pat,
}

fn fx_with(mode: Mode, cfg: GitHubConfig, key: &str) -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let (name, body, cred, kind) = match mode {
        Mode::App => (
            "app",
            key.to_string(),
            GhCred::App {
                app_id: APP_ID.into(),
            },
            CredKind::GitHubApp,
        ),
        Mode::Pat => ("pat", "pat-token\n".to_string(), GhCred::Pat, CredKind::Pat),
    };
    let p = dir.path().join(name);
    std::fs::write(&p, body).unwrap();
    std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let secret = SecretRef::File(p);
    let t = Arc::new(Seq {
        server: cfg.deployment == Deployment::Server,
        ..Seq::new()
    });
    let clock = Arc::new(AtomicI64::new(NOW));
    let c = clock.clone();
    let mut ids = BTreeMap::from([(
        IdentityId(name.into()),
        GitHubIdentity {
            secret: secret.clone(),
            cred,
            role: GhRole::Sync,
            account_id: None,
        },
    )]);
    // Delegated users (§7.5): their own tokens, bound to their ids.
    for (u, acct) in USER_TOKENS {
        let p = dir.path().join(format!("user-{u}"));
        std::fs::write(&p, format!("ghu_{u}-token\n")).unwrap();
        std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        ids.insert(
            IdentityId(format!("user-{u}")),
            GitHubIdentity {
                secret: SecretRef::File(p),
                cred: GhCred::UserToken,
                role: GhRole::User,
                account_id: Some(acct),
            },
        );
    }
    let host = GitHubHost::new(HostId::new("gh").unwrap(), t.clone(), ids, cfg)
        .unwrap()
        .with_clock(Clock::fixed(move || c.load(Ordering::SeqCst)));
    let id = host.sync_identity();
    Fx {
        _dir: dir,
        t,
        host,
        id,
        clock,
        secret,
        kind,
    }
}

/// Delegated users of the fixture and their account ids.
const USER_TOKENS: [(&str, u64); 2] = [("alice", 11), ("erin", 15)];

fn fx(mode: Mode) -> Fx {
    fx_with(mode, cfg(), PKCS1)
}

impl Fx {
    fn list(&self) -> Result<Vec<RepoMeta>, HostError> {
        let mut out = Vec::new();
        let mut page: Option<PageToken> = None;
        loop {
            let p = block_on(self.host.list_repos(&self.id, page))?;
            out.extend(p.items);
            match p.next {
                Some(n) => page = Some(n),
                None => return Ok(out),
            }
        }
    }
    fn get(&self, id: &str) -> Result<RepoMeta, HostError> {
        block_on(self.host.get_repo(&self.id, &HostRepoId::new(id).unwrap()))
    }
    fn prs(&self, id: &str) -> Result<Vec<lanternfish_scm::host::PrMeta>, HostError> {
        block_on(
            self.host
                .list_prs(&self.id, &HostRepoId::new(id).unwrap(), None),
        )
        .map(|p| p.items)
    }
    fn record(&self) -> CredentialRecord {
        CredentialRecord {
            id: self.id.id.clone(),
            host: HostId::new("gh").unwrap(),
            role: IdentityRole::Sync,
            principal: None,
            kind: self.kind,
            secret: self.secret.clone(),
            scopes: vec![],
            expires_at: Some(UnixMillis(NOW + 90 * 86_400_000)),
        }
    }
    fn validate(&self) -> Result<lanternfish_scm::cred::CredentialReport, HostError> {
        block_on(self.host.validate_credential(&self.record()))
    }
    /// Every request carried the pinned headers, a Bearer token the
    /// fixture knows, no conditional header, and matched an exchange.
    fn assert_clean(&self) {
        assert!(self.t.misses().is_empty(), "misses: {:?}", self.t.misses());
        for (label, r) in self.t.log() {
            let h = |n: &str| r.header(n).map(|v| v.expose().to_string());
            assert_ne!(label, "?", "unknown Authorization on {}", r.path_and_query);
            assert!(h("Authorization").unwrap().starts_with("Bearer "));
            assert_eq!(h("Accept").as_deref(), Some("application/vnd.github+json"));
            assert_eq!(h("X-GitHub-Api-Version").as_deref(), Some("2022-11-28"));
            assert_eq!(h("User-Agent").as_deref(), Some("lanternfish-scm"));
            assert_eq!(h("If-None-Match"), None, "no ETag cache (R10)");
            assert_eq!(h("Sudo"), None);
            assert!(r.path_and_query.starts_with('/'));
        }
    }
}

fn ids(ms: &[RepoMeta]) -> Vec<String> {
    ms.iter().map(|m| m.key.repo.as_str().to_string()).collect()
}

fn class(r: Result<impl std::fmt::Debug, HostError>) -> ErrorClass {
    r.unwrap_err().class()
}

const ACME_LIST: &str = "/installation/repositories?per_page=2&page=1";
const PAT_ACME_1: &str = "/orgs/acme/repos?type=all&sort=created&direction=asc&per_page=2&page=1";
const PAT_ACME_2: &str = "/orgs/acme/repos?type=all&sort=created&direction=asc&per_page=2&page=2";
const PULLS_1: &str =
    "/repos/acme/app/pulls?state=open&sort=created&direction=asc&per_page=2&page=1";

// ---- inventory -------------------------------------------------------------

/// App mode: one JWT read of each installation, one narrowed mint per
/// organisation, the pin check, then every page; the R1 visibility table,
/// flags and URLs built from configuration.
#[test]
fn app_inventory_lists_every_org() {
    let f = fx(Mode::App);
    let all = f.list().unwrap();
    assert_eq!(
        ids(&all),
        ["1001", "1002", "1003", "1004", "1005", "1006", "2001"]
    );
    let by: BTreeMap<String, &RepoMeta> = all
        .iter()
        .map(|m| (m.key.repo.as_str().to_string(), m))
        .collect();
    assert_eq!(by["1001"].visibility, Visibility::Private);
    assert_eq!(by["1002"].visibility, Visibility::Public);
    assert_eq!(by["1003"].visibility, Visibility::Internal, "R1");
    assert!(by["1004"].archived && !by["1004"].disabled);
    assert!(by["1005"].disabled);
    assert!(f.host.skip_reconcile(by["1005"]));
    assert_eq!(by["1001"].clone_url, format!("{GIT}/acme/app.git"));
    assert_eq!(by["2001"].clone_url, format!("{GIT}/tools/lib.git"));
    assert_eq!(by["1001"].repo_id, "gh/acme/app");
    assert_eq!(
        by["1001"].default_branch.as_deref(),
        Some("refs/heads/main")
    );
    assert!(by["1001"].updated_at.is_some());
    // The listing never sets fork_of (only a get_repo reads `parent`).
    assert!(by["1006"].fork_of.is_none());
    for m in &all {
        assert!(
            !m.clone_url.contains("evil"),
            "body URLs are never used (S7)"
        );
    }
    // One installation read and one mint per organisation.
    assert_eq!(f.t.count("app GET /orgs/acme/installation"), 1);
    assert_eq!(f.t.count("POST /app/installations/501/access_tokens"), 1);
    assert_eq!(f.t.count("POST /app/installations/502/access_tokens"), 1);
    // The pin check runs with the installation token.
    assert_eq!(
        f.t.paths()
            .iter()
            .filter(|p| p.ends_with("inst-acme GET /orgs/acme"))
            .count(),
        1
    );
    assert_eq!(f.t.count("inst-tools GET /orgs/tools"), 1);
    // The mint asked for read-only permissions (members: OwningOrg; no
    // pull_requests without pr_sources).
    let post =
        f.t.log()
            .into_iter()
            .find(|(_, r)| r.method == Method::Post)
            .unwrap()
            .1;
    let body: serde_json::Value = serde_json::from_slice(post.body.as_ref().unwrap()).unwrap();
    assert_eq!(
        body,
        serde_json::json!({"permissions": {"contents": "read", "members": "read", "metadata": "read"}})
    );
    let t = f.host.cached_token(0).unwrap();
    assert!(t.narrowed);
    assert_eq!(t.expires_at.0, NOW + 3_600_000);
    f.assert_clean();
    // A second pass reuses the cached tokens.
    assert_eq!(ids(&f.list().unwrap()).len(), 7);
    assert_eq!(f.t.count("POST /app/installations/501"), 1);
    // The git credential is the organisation's token.
    let c = f.host.git_cred_for(by["2001"], &f.id).unwrap().unwrap();
    assert!(c.authorization.is_some());
}

/// PAT mode lists the same repositories with the same metadata through
/// `/orgs/{org}/repos` (whose `next` is in the by-id form, F6).
#[test]
fn pat_inventory_matches_app_inventory() {
    let a = fx(Mode::App).list().unwrap();
    let f = fx(Mode::Pat);
    let p = f.list().unwrap();
    assert_eq!(a, p);
    assert_eq!(f.t.count("pat GET /orgs/acme/repos"), 3);
    assert_eq!(
        f.t.paths()
            .iter()
            .filter(|p| p.ends_with("GET /orgs/acme"))
            .count(),
        1
    );
    f.assert_clean();
}

/// The configured id is checked for every credential kind: the org's id
/// (L3), the installation's `account.id` (R3) and every row's `owner.id`.
#[test]
fn organisation_pins() {
    for mode in [Mode::App, Mode::Pat] {
        let label = if mode == Mode::App {
            "inst-acme"
        } else {
            "pat"
        };
        // The login now answers with another id (renamed and re-registered).
        let f = fx(mode);
        f.t.get(
            label,
            "/orgs/acme",
            json(200, serde_json::json!({"login": "acme", "id": 999})),
        );
        assert_eq!(class(f.list()), ErrorClass::Protocol);
        assert_eq!(f.t.count("/repos"), 0, "no row is read");
        // A row owned by another account.
        let f = fx(mode);
        let path = if mode == Mode::App {
            ACME_LIST
        } else {
            PAT_ACME_1
        };
        let mut rows = stand_rows(&f, label, path);
        rows_mut(&mut rows, mode)[0]["owner"]["id"] = 200.into();
        f.t.get(label, path, Ok(rows));
        assert_eq!(class(f.list()), ErrorClass::Protocol);
    }
    // The installation belongs to another account.
    let f = fx(Mode::App);
    let mut inst = body_of(&f, "app", "/orgs/acme/installation");
    inst["account"]["id"] = 4242.into();
    f.t.get("app", "/orgs/acme/installation", json(200, inst));
    let e = f.list().unwrap_err();
    assert_eq!(e.class(), ErrorClass::Protocol);
    assert!(format!("{e}").contains("4242"), "{e}");
    assert_eq!(f.t.count("POST"), 0, "no token is minted for it");
}

fn stand_response(f: &Fx, label: &str, path: &str) -> Response {
    let key = ReplayKey {
        method: Method::Get,
        path_and_query: path.into(),
        sudo: Some(label.into()),
    };
    let r = block_on(f.t.inner.send({
        let mut r = Request::get(path);
        r.headers.push((
            "Authorization".into(),
            lanternfish_scm::http::HeaderValue::sensitive(
                labels().into_iter().find(|(_, l)| l == label).unwrap().0,
            ),
        ));
        r
    }))
    .unwrap();
    assert_ne!(r.status, 599, "{key:?}");
    r
}

fn stand_rows(f: &Fx, label: &str, path: &str) -> Response {
    stand_response(f, label, path)
}

fn body_of(f: &Fx, label: &str, path: &str) -> serde_json::Value {
    serde_json::from_slice(&stand_response(f, label, path).body).unwrap()
}

/// The rows array of a listing response (App: inside the envelope).
fn rows_mut(r: &mut Response, mode: Mode) -> RowsGuard<'_> {
    let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
    RowsGuard { r, v, mode }
}

struct RowsGuard<'a> {
    r: &'a mut Response,
    v: serde_json::Value,
    mode: Mode,
}

impl std::ops::Index<usize> for RowsGuard<'_> {
    type Output = serde_json::Value;
    fn index(&self, i: usize) -> &serde_json::Value {
        match self.mode {
            Mode::App => &self.v["repositories"][i],
            Mode::Pat => &self.v[i],
        }
    }
}
impl std::ops::IndexMut<usize> for RowsGuard<'_> {
    fn index_mut(&mut self, i: usize) -> &mut serde_json::Value {
        match self.mode {
            Mode::App => &mut self.v["repositories"][i],
            Mode::Pat => &mut self.v[i],
        }
    }
}
impl Drop for RowsGuard<'_> {
    fn drop(&mut self) {
        self.r.body = serde_json::to_vec(&self.v).unwrap();
    }
}

/// §4.3: any paging anomaly fails the whole listing; none yields a shorter
/// list. Each edit models an inferred host misbehaviour.
#[test]
fn paging_anomalies_fail_the_listing() {
    type Edit = Box<dyn Fn(&mut Response)>;
    let link = |l: &'static str| -> Edit {
        Box::new(move |r: &mut Response| {
            r.headers.retain(|(k, _)| k != "link");
            if !l.is_empty() {
                r.headers.push(("link".into(), l.into()));
            }
        })
    };
    let mut cases: Vec<(&str, Mode, &str, Edit)> = vec![
        (
            "off-origin next",
            Mode::Pat,
            PAT_ACME_1,
            link("<https://evil.example.test/organizations/100/repos?page=2>; rel=\"next\""),
        ),
        (
            "next skips a page",
            Mode::Pat,
            PAT_ACME_1,
            link("<https://api.github.example.test/organizations/100/repos?page=3>; rel=\"next\""),
        ),
        ("next without rel", Mode::Pat, PAT_ACME_1, link("<garbage")),
        (
            "empty page with next",
            Mode::Pat,
            PAT_ACME_1,
            Box::new(|r: &mut Response| r.body = b"[]".to_vec()),
        ),
        (
            "page larger than asked",
            Mode::Pat,
            PAT_ACME_2,
            Box::new(|r: &mut Response| {
                let mut v: Vec<serde_json::Value> = serde_json::from_slice(&r.body).unwrap();
                let mut extra = v[0].clone();
                extra["id"] = 1099.into();
                v.push(extra);
                r.body = serde_json::to_vec(&v).unwrap();
            }),
        ),
        (
            "id repeated across pages",
            Mode::Pat,
            PAT_ACME_2,
            Box::new(|r: &mut Response| {
                let mut v: Vec<serde_json::Value> = serde_json::from_slice(&r.body).unwrap();
                v[0]["id"] = 1001.into();
                r.body = serde_json::to_vec(&v).unwrap();
            }),
        ),
        (
            "total_count moves",
            Mode::App,
            "/installation/repositories?per_page=2&page=2",
            Box::new(|r: &mut Response| {
                let mut v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
                v["total_count"] = 7.into();
                r.body = serde_json::to_vec(&v).unwrap();
            }),
        ),
        (
            "last page short of total_count",
            Mode::App,
            "/installation/repositories?per_page=2&page=3",
            Box::new(|r: &mut Response| {
                let mut v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
                v["repositories"].as_array_mut().unwrap().pop();
                r.body = serde_json::to_vec(&v).unwrap();
            }),
        ),
        ("last page drops its link", Mode::App, ACME_LIST, link("")),
        (
            "listing redirected",
            Mode::Pat,
            PAT_ACME_1,
            Box::new(|r: &mut Response| {
                r.status = 301;
                r.headers = vec![("location".into(), format!("{API}/x"))];
            }),
        ),
        (
            "304 without an ETag cache",
            Mode::Pat,
            PAT_ACME_1,
            Box::new(|r: &mut Response| r.status = 304),
        ),
        (
            "missing private",
            Mode::Pat,
            PAT_ACME_1,
            Box::new(|r: &mut Response| {
                let mut v: Vec<serde_json::Value> = serde_json::from_slice(&r.body).unwrap();
                v[0].as_object_mut().unwrap().remove("private");
                r.body = serde_json::to_vec(&v).unwrap();
            }),
        ),
    ];
    cases.push((
        "mid-sequence failure",
        Mode::Pat,
        PAT_ACME_2,
        Box::new(|r: &mut Response| r.status = 502),
    ));
    for (what, mode, path, edit) in cases {
        let f = fx(mode);
        let label = if mode == Mode::App {
            "inst-acme"
        } else {
            "pat"
        };
        let mut r = stand_response(&f, label, path);
        edit(&mut r);
        f.t.get(label, path, Ok(r));
        match f.list() {
            Ok(v) => panic!("{what}: listed {} repos", v.len()),
            Err(e) => assert!(
                matches!(e.class(), ErrorClass::Protocol | ErrorClass::Transient),
                "{what}: {e}"
            ),
        }
    }
    // The page cap fails instead of truncating.
    let f = fx_with(
        Mode::Pat,
        GitHubConfig {
            max_pages: 2,
            ..cfg()
        },
        PKCS1,
    );
    assert_eq!(class(f.list()), ErrorClass::Protocol);
    // A server deployment needs the `/api/v3` prefix on every path.
    let f = fx_with(
        Mode::Pat,
        GitHubConfig {
            deployment: Deployment::Server,
            ..cfg()
        },
        PKCS1,
    );
    let _ = f.list();
    assert!(
        f.t.paths().iter().all(|p| p.contains(" /api/v3/")),
        "{:?}",
        f.t.paths()
    );
}

// ---- repository reads and identifiers (§4.4) -------------------------------

#[test]
fn get_repo_echo_rename_gone_and_transfer() {
    for (mode, label) in [(Mode::App, "inst-acme"), (Mode::Pat, "pat")] {
        let f = fx(mode);
        f.list().unwrap();
        // Echo: the answer is the repository asked about.
        assert_eq!(f.get("1001").unwrap().repo_id, "gh/acme/app");
        // A fork of a configured organisation's repository.
        let fork = f.get("1006").unwrap();
        assert_eq!(
            fork.fork_of,
            Some(RepoKey::new(
                HostId::new("gh").unwrap(),
                HostRepoId::new("1001").unwrap()
            ))
        );
        // The name now answers with another repository (rule 1): no result
        // for ours, never "gone", and an inventory refresh.
        let mut other = body_of(&f, label, "/repos/acme/app");
        other["id"] = 1002.into();
        f.t.get(label, "/repos/acme/app", json(200, other));
        assert_eq!(class(f.get("1001")), ErrorClass::Transient);
        assert!(
            f.host
                .take_refresh()
                .contains(&HostRepoId::new("1001").unwrap())
        );
        // 404 is unconfirmed gone.
        f.host.remember(&meta_at("1099", "gh/acme/gone"));
        match f.get("1099").unwrap_err() {
            HostError::ResourceGone { confirmed, .. } => assert!(!confirmed),
            e => panic!("{e}"),
        }
        // Answered by an owner outside the configured organisations.
        let mut out = body_of(&f, label, "/repos/acme/app");
        out["owner"]["id"] = 31337.into();
        f.t.get(label, "/repos/acme/app", json(200, out));
        match f.get("1001").unwrap_err() {
            HostError::ResourceGone { confirmed, .. } => assert!(!confirmed),
            e => panic!("{e}"),
        }
        // Transferred to tools (same id): moves record it, not a delete.
        let mut moved = body_of(&f, label, "/repos/acme/app");
        moved["owner"] = serde_json::json!({"login": "tools", "id": 200});
        f.t.get(label, "/repos/acme/app", json(200, moved));
        let m = f.get("1001").unwrap();
        assert_eq!(m.repo_id, "gh/tools/app");
        assert_eq!(
            f.host.take_moves(),
            vec![RepoEvent::Transferred {
                repo: m.key.clone(),
                from: "acme".into(),
                to: "tools".into()
            }]
        );
        assert!(f.host.take_moves().is_empty());
        // An id never listed is Transient (location unknown), not gone.
        assert_eq!(class(f.get("5555")), ErrorClass::Transient);
    }
}

/// Review fix (§5.5, L2, L3 on the git side): before and after every git
/// exchange the name git will fetch must still answer with the repo's id,
/// owned by a pinned organisation, and derive the URL git uses. A deleted
/// and re-created name, a reclaimed organisation login, or a stale stored
/// URL refuses (never "gone", an inventory refresh). The check never
/// mints: an installation token too close to expiry refuses without a
/// request.
#[test]
fn git_location_confirms_id_owner_and_url() {
    for (mode, label) in [(Mode::App, "inst-acme"), (Mode::Pat, "pat")] {
        let f = fx(mode);
        let metas = f.list().unwrap();
        let app = metas
            .iter()
            .find(|m| m.key.repo.as_str() == "1001")
            .unwrap()
            .clone();
        assert_eq!(app.clone_url, format!("{GIT}/acme/app.git"));
        let confirm =
            |m: &RepoMeta, url: &str| block_on(f.host.confirm_git_location(&f.id, m, url));
        let posts = f.t.count("POST");
        let reads = f.t.count("GET /repos/acme/app");
        confirm(&app, &app.clone_url).unwrap();
        assert_eq!(f.t.count("GET /repos/acme/app"), reads + 1);
        // The name now answers with another repository.
        let mut other = body_of(&f, label, "/repos/acme/app");
        other["id"] = 1099.into();
        f.t.get(label, "/repos/acme/app", json(200, other));
        assert_eq!(class(confirm(&app, &app.clone_url)), ErrorClass::Transient);
        assert!(f.host.take_refresh().contains(&hid("1001")));
        // The login was reclaimed: the row's owner is not the pinned id.
        let mut reclaimed = body_of(&f, label, "/repos/acme/app");
        reclaimed["owner"]["id"] = 999.into();
        f.t.get(label, "/repos/acme/app", json(200, reclaimed));
        assert!(confirm(&app, &app.clone_url).is_err());
        // The URL git would use is not the one the read derives.
        let stale = format!("{GIT}/acme/app-old.git");
        assert_eq!(class(confirm(&app, &stale)), ErrorClass::Transient);
        assert!(f.host.take_refresh().contains(&hid("1001")));
        // Another host's repo is never confirmed.
        let mut foreign = app.clone();
        foreign.key = RepoKey::new(HostId::new("other").unwrap(), hid("1001"));
        assert_eq!(
            class(confirm(&foreign, &app.clone_url)),
            ErrorClass::Protocol
        );
        assert_eq!(f.t.count("POST"), posts, "the check never mints");
        if mode == Mode::App {
            // 14 min left (below a fetch's floor, enough for the read):
            // still confirmed. 30 s left: refused, no request, no mint.
            f.clock.store(NOW + 46 * 60_000, Ordering::SeqCst);
            confirm(&app, &app.clone_url).unwrap();
            f.clock.store(NOW + 3_600_000 - 30_000, Ordering::SeqCst);
            let n = f.t.log().len();
            assert_eq!(
                class(confirm(&app, &app.clone_url)),
                ErrorClass::CredentialFailure
            );
            assert_eq!(f.t.log().len(), n, "no request, no mint");
        }
    }
}

fn meta_at(id: &str, repo_id: &str) -> RepoMeta {
    RepoMeta {
        key: RepoKey::new(HostId::new("gh").unwrap(), HostRepoId::new(id).unwrap()),
        repo_id: repo_id.into(),
        clone_url: format!("{GIT}/{}.git", repo_id.trim_start_matches("gh/")),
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

/// R6: a redirect on a repository call means "moved" in both forms (a 3xx
/// response, and the real transport's refusal); never gone. Any other
/// refusal is Protocol.
#[test]
fn redirects_mean_moved_in_both_forms() {
    let moved = |a: Answer| {
        let f = fx(Mode::Pat);
        f.list().unwrap();
        f.t.get("pat", "/repos/acme/app", a);
        let e = f.get("1001").unwrap_err();
        (e.class(), f.host.take_refresh())
    };
    let r301 = Ok(Response {
        status: 301,
        headers: vec![("location".into(), format!("{API}/repositories/1001"))],
        body: vec![],
    });
    for a in [
        r301,
        Err(TransportError::Refused("redirect status 301".into())),
        Err(TransportError::Refused("redirect".into())),
    ] {
        let (c, refresh) = moved(a);
        assert_eq!(c, ErrorClass::Transient);
        assert!(refresh.contains(&HostRepoId::new("1001").unwrap()));
    }
    let (c, refresh) = moved(Err(TransportError::Refused("body not JSON".into())));
    assert_eq!(c, ErrorClass::Protocol);
    assert!(refresh.is_empty());
    // A PR listing redirected is moved too.
    let f = fx(Mode::Pat);
    f.list().unwrap();
    f.t.get(
        "pat",
        PULLS_1,
        Err(TransportError::Refused("redirect status 307".into())),
    );
    assert_eq!(class(f.prs("1001")), ErrorClass::Transient);
    assert!(!f.host.take_refresh().is_empty());
}

// ---- PR sources (§6.5) -----------------------------------------------------

/// PR 1 closes after page one. PR 3 shifts onto page one, so the old
/// page one and the new page two would silently omit its source branch.
#[test]
fn pr_sources_unknown_when_open_prs_shift_between_pages() {
    let f = fx(Mode::Pat);
    f.list().unwrap();
    let p2 = PULLS_1.replace("page=1", "page=2");
    let mut first = stand_response(&f, "pat", PULLS_1);
    let mut a: Vec<serde_json::Value> = serde_json::from_slice(&first.body).unwrap();
    let mut b = body_of(&f, "pat", &p2);
    let b = b.as_array_mut().unwrap();
    a.remove(0);
    a.push(b.remove(0));
    first.body = serde_json::to_vec(&a).unwrap();
    f.t.once_nth(Method::Get, "pat", PULLS_1, 1, Ok(first));
    f.t.get("pat", &p2, json(200, serde_json::json!(b)));
    assert_eq!(class(f.prs("1001")), ErrorClass::Transient);
    f.assert_clean();
}

/// PR 1 closes before the terminal page is read, then reopens. Page one
/// looks unchanged on verification but the first read of page two missed
/// a continuously open PR.
#[test]
fn pr_sources_unknown_when_only_the_terminal_page_changed() {
    let f = fx(Mode::Pat);
    f.list().unwrap();
    let p2 = PULLS_1.replace("page=1", "page=2");
    let stable = body_of(&f, "pat", &p2);
    f.t.get("pat", &p2, json(200, serde_json::json!([stable[1]])));
    assert_eq!(class(f.prs("1001")), ErrorClass::Transient);
    f.assert_clean();
}

#[test]
fn pr_sources_unknown_when_a_linked_page_is_empty() {
    let f = fx(Mode::Pat);
    f.list().unwrap();
    let p2 = PULLS_1.replace("page=1", "page=2");
    for _ in 0..2 {
        f.t.get("pat", &p2, json(200, serde_json::json!([])));
    }
    assert_eq!(class(f.prs("1001")), ErrorClass::Transient);
    f.assert_clean();
}

/// Page one stays stable. Closure of PR 3 on page two moves PR 5
/// off the next offset. Checking only page one would accept the gap.
#[test]
fn pr_sources_unknown_when_a_middle_page_shifts() {
    let f = fx(Mode::Pat);
    f.list().unwrap();
    let p2 = PULLS_1.replace("page=1", "page=2");
    let p3 = PULLS_1.replace("page=1", "page=3");
    let initial = body_of(&f, "pat", &p2);
    let mut moved = initial[0].clone();
    moved["number"] = 5.into();
    moved["head"]["ref"] = "five".into();
    let mut last = initial[1].clone();
    last["number"] = 6.into();
    let next = format!("<{API}{p3}>; rel=\"next\"");
    f.t.get(
        "pat",
        &p2,
        with_headers(200, &[("link", &next)], initial.clone()),
    );
    f.t.get("pat", &p3, json(200, serde_json::json!([last])));
    f.t.get(
        "pat",
        &p2,
        with_headers(
            200,
            &[("link", &next)],
            serde_json::json!([initial[1], moved]),
        ),
    );
    assert_eq!(class(f.prs("1001")), ErrorClass::Transient);
    f.assert_clean();
}

#[test]
fn pr_sources_rules() {
    for (mode, label) in [(Mode::App, "inst-acme"), (Mode::Pat, "pat")] {
        let f = fx(mode);
        f.list().unwrap();
        let prs = f.prs("1001").unwrap();
        let got: Vec<(String, String, bool)> = prs
            .iter()
            .map(|p| (p.id.clone(), p.source_ref.clone(), p.same_repo))
            .collect();
        assert_eq!(
            got,
            [
                ("1".into(), "refs/heads/feature/x".into(), true),
                ("2".into(), "refs/heads/fix".into(), false),
                ("3".into(), "refs/heads/topic/y".into(), true),
                ("4".into(), "refs/heads/gone-fork".into(), false),
            ]
        );
        // A non-empty listing needs no echo read.
        assert!(
            !f.t.paths()
                .iter()
                .any(|p| p.ends_with("GET /repos/acme/app"))
        );
        // Any row whose base is another repository fails the listing.
        let mut r = stand_response(&f, label, PULLS_1);
        let mut v: Vec<serde_json::Value> = serde_json::from_slice(&r.body).unwrap();
        v[1]["base"]["repo"]["id"] = 1002.into();
        r.body = serde_json::to_vec(&v).unwrap();
        f.t.get(label, PULLS_1, Ok(r));
        assert_eq!(class(f.prs("1001")), ErrorClass::Transient);
        assert!(
            f.host
                .take_refresh()
                .contains(&HostRepoId::new("1001").unwrap())
        );
        // A PR listing that fails mid-sequence is unknown, never shorter.
        let p2 = PULLS_1.replace("page=1", "page=2");
        f.t.get(
            label,
            &p2,
            json(502, serde_json::json!({"message": "Bad gateway"})),
        );
        assert!(f.prs("1001").is_err());
        // An empty listing is followed by one id-echo read.
        assert!(f.prs("1002").unwrap().is_empty());
        assert!(
            f.t.paths()
                .iter()
                .any(|p| p.ends_with("GET /repos/acme/site"))
        );
        // …and if the name now belongs to another repository, the empty
        // listing is not believed.
        let mut other = body_of(&f, label, "/repos/acme/site");
        other["id"] = 1003.into();
        f.t.get(label, "/repos/acme/site", json(200, other));
        assert_eq!(class(f.prs("1002")), ErrorClass::Transient);
        f.assert_clean();
    }
}

// ---- rate limits (§8) ------------------------------------------------------

/// A 403 with any rate-limit marker (and a 429) is Throttled in every
/// context, including the collaborator read at validation and the App's
/// own installation and mint calls; then the credential fails fast
/// without a request.
#[test]
fn rate_limited_is_throttled_everywhere() {
    type Run = fn(&Fx) -> Result<(), HostError>;
    let list: Run = |f| f.list().map(|_| ());
    let get: Run = |f| f.get("1001").map(|_| ());
    let prs: Run = |f| f.prs("1001").map(|_| ());
    let validate: Run = |f| f.validate().map(|_| ());
    // (mode, prepare by listing first, label, method, path, run)
    let ctxs: Vec<(Mode, bool, &str, Method, &str, Run)> = vec![
        (Mode::Pat, false, "pat", Method::Get, PAT_ACME_1, list),
        (Mode::Pat, false, "pat", Method::Get, "/orgs/acme", list),
        (Mode::App, false, "inst-acme", Method::Get, ACME_LIST, list),
        (
            Mode::App,
            false,
            "app",
            Method::Get,
            "/orgs/acme/installation",
            list,
        ),
        (
            Mode::App,
            false,
            "app",
            Method::Post,
            "/app/installations/501/access_tokens",
            list,
        ),
        (Mode::Pat, true, "pat", Method::Get, "/repos/acme/app", get),
        (
            Mode::App,
            true,
            "inst-acme",
            Method::Get,
            "/repos/acme/app",
            get,
        ),
        (Mode::Pat, true, "pat", Method::Get, PULLS_1, prs),
        (Mode::Pat, false, "pat", Method::Get, "/user", validate),
        (
            Mode::Pat,
            false,
            "pat",
            Method::Get,
            "/repos/acme/app/collaborators?per_page=1&page=1",
            validate,
        ),
        (
            Mode::App,
            false,
            "inst-acme",
            Method::Get,
            "/repos/acme/app/collaborators?per_page=1&page=1",
            validate,
        ),
        (
            Mode::App,
            false,
            "app",
            Method::Get,
            "/orgs/acme/installation",
            validate,
        ),
    ];
    for (mode, prep, label, method, path, run) in ctxs {
        for (marker, answer) in rate_limited_answers() {
            let f = fx(mode);
            if prep {
                f.list().unwrap();
            }
            f.t.once(method, label, path, answer);
            let e = run(&f).unwrap_err();
            assert_eq!(e.class(), ErrorClass::Throttled, "{path} {marker}: {e}");
            // Blocked: the next attempt sends nothing more with the
            // throttled credential (an App may still sign a JWT and mint).
            let sent = |f: &Fx| f.t.log().iter().filter(|(l, _)| l == label).count();
            let before = sent(&f);
            let again = run(&f);
            if label != "app" {
                assert_eq!(class(again), ErrorClass::Throttled, "{path} {marker}");
                assert_eq!(sent(&f), before, "{path} {marker}: failed fast");
            }
            assert!(!f.host.drain_throttle().is_empty(), "{path} {marker}");
        }
    }
    // A plain 403 on the collaborator read is a refusal, not a throttle.
    let f = fx(Mode::Pat);
    f.t.get(
        "pat",
        "/repos/acme/app/collaborators?per_page=1&page=1",
        json(403, serde_json::json!({"message": "Must have push access to view repository collaborators."})),
    );
    let rep = f.validate().unwrap();
    assert!(!rep.accepted);
    assert!(
        rep.rejections.iter().any(|r| r.contains("collaborators")),
        "{rep:?}"
    );
}

// ---- tokens (§5.3–§5.5) ----------------------------------------------------

/// One fresh installation token before a 401 is classified; a second 401
/// is a credential failure (never gone), with exactly one re-mint.
#[test]
fn app_401_re_mints_once() {
    let unauthorised = || json(401, serde_json::json!({"message": "Bad credentials"}));
    let f = fx(Mode::App);
    f.t.get("inst-acme", "/orgs/acme", unauthorised());
    assert_eq!(f.list().unwrap().len(), 7);
    assert_eq!(f.t.count("POST /app/installations/501/access_tokens"), 2);
    let f = fx(Mode::App);
    f.list().unwrap();
    f.t.get("inst-acme", "/repos/acme/app", unauthorised());
    f.t.get("inst-acme", "/repos/acme/app", unauthorised());
    assert_eq!(class(f.get("1001")), ErrorClass::CredentialFailure);
    assert_eq!(f.t.count("POST /app/installations/501/access_tokens"), 2);
    // PATs are never retried.
    let f = fx(Mode::Pat);
    f.list().unwrap();
    f.t.get("pat", "/repos/acme/app", unauthorised());
    assert_eq!(class(f.get("1001")), ErrorClass::CredentialFailure);
    assert_eq!(f.t.count("pat GET /repos/acme/app"), 1);
}

/// The cache replaces a token below 30 min of life; git refuses one below
/// 15 min; `refresh_tokens` keeps every organisation fresh.
#[test]
fn token_cache_margins() {
    let f = fx(Mode::App);
    block_on(f.host.refresh_tokens(&f.id)).unwrap();
    assert_eq!(f.t.count("POST"), 2);
    let m = meta_at("1001", "gh/acme/app");
    f.host.remember(&m);
    assert!(f.host.git_cred_for(&m, &f.id).is_ok());
    // 25 min later: 35 min left, still fresh.
    f.clock.store(NOW + 25 * 60_000, Ordering::SeqCst);
    block_on(f.host.refresh_tokens(&f.id)).unwrap();
    assert_eq!(f.t.count("POST"), 2);
    // 46 min later: 14 min left. Git refuses it.
    f.clock.store(NOW + 46 * 60_000, Ordering::SeqCst);
    assert_eq!(
        f.host.git_cred_for(&m, &f.id).unwrap_err().class(),
        ErrorClass::CredentialFailure
    );
    // 31 min: 29 min left, so a REST call re-mints first. (The JWT of a
    // moved clock is unknown to the fixture: the mint is a miss, which
    // proves it was attempted and the stale token was not used.)
    let f = fx(Mode::App);
    block_on(f.host.refresh_tokens(&f.id)).unwrap();
    f.clock.store(NOW + 31 * 60_000, Ordering::SeqCst);
    assert!(block_on(f.host.refresh_tokens(&f.id)).is_err());
    assert!(
        f.t.paths()
            .iter()
            .any(|p| p.starts_with("? GET /orgs/acme/installation"))
    );
}

#[test]
fn refresh_continues_after_an_installation_fails() {
    let f = fx(Mode::App);
    f.t.get(
        "app",
        "/orgs/acme/installation",
        json(404, serde_json::json!({})),
    );
    assert!(block_on(f.host.refresh_tokens(&f.id)).is_err());
    assert!(f.host.cached_token(0).is_none());
    assert!(f.host.cached_token(1).is_some());
    // On recovery only the missing token needs minting.
    block_on(f.host.refresh_tokens(&f.id)).unwrap();
    assert_eq!(f.t.count("POST"), 2);
    f.assert_clean();
}

#[test]
fn refresh_reports_each_failed_org_with_its_error_class() {
    let f = fx(Mode::App);
    f.t.get(
        "app",
        "/orgs/acme/installation",
        json(404, serde_json::json!({})),
    );
    let mut other = body_of(&f, "app", "/orgs/tools/installation");
    other["account"]["id"] = 711.into();
    f.t.get("app", "/orgs/tools/installation", json(200, other));
    let errors: Vec<_> = block_on(f.host.refresh_tokens_by_org(&f.id))
        .unwrap()
        .into_iter()
        .map(|(org, e)| (org, e.class()))
        .collect();
    assert_eq!(
        errors,
        [
            ("acme", ErrorClass::CredentialFailure),
            ("tools", ErrorClass::Protocol)
        ]
    );
    assert_eq!(f.t.count("POST"), 0);
    f.assert_clean();
}

/// Both PEM encodings of the App key work end to end.
#[test]
fn pkcs8_app_key_lists_too() {
    let f = fx_with(Mode::App, cfg(), PKCS8);
    assert_eq!(f.list().unwrap().len(), 7);
    f.assert_clean();
}

#[test]
fn suspended_or_missing_installation_is_a_credential_failure() {
    let f = fx(Mode::App);
    let mut inst = body_of(&f, "app", "/orgs/acme/installation");
    inst["suspended_at"] = "2026-11-01T00:00:00Z".into();
    f.t.get("app", "/orgs/acme/installation", json(200, inst.clone()));
    assert_eq!(class(f.list()), ErrorClass::CredentialFailure);
    assert_eq!(f.t.count("POST"), 0);
    f.t.get("app", "/orgs/acme/installation", json(200, inst));
    let rep = f.validate().unwrap();
    assert!(!rep.accepted && rep.rejections.iter().any(|r| r.contains("suspended")));
    let f = fx(Mode::App);
    f.t.get(
        "app",
        "/orgs/acme/installation",
        json(404, serde_json::json!({"message": "Not Found"})),
    );
    assert_eq!(class(f.list()), ErrorClass::CredentialFailure);
    // A refused mint is a credential failure too (never gone).
    let f = fx(Mode::App);
    f.t.once(
        Method::Post,
        "app",
        "/app/installations/501/access_tokens",
        json(422, serde_json::json!({"message": "The permissions requested are not granted to this installation."})),
    );
    assert_eq!(class(f.list()), ErrorClass::CredentialFailure);
}

// ---- validation (§5.3) -----------------------------------------------------

#[test]
fn app_validation() {
    let f = fx(Mode::App);
    let rep = f.validate().unwrap();
    assert!(rep.accepted, "{rep:?}");
    assert!(rep.rejections.is_empty());
    assert_eq!(rep.expires_at, Some(UnixMillis(NOW + 3_600_000)));
    // The collaborator read ran with each org's narrowed token.
    assert_eq!(f.t.count("inst-acme GET /repos/acme/app/collaborators"), 1);
    assert_eq!(
        f.t.count("inst-tools GET /repos/tools/lib/collaborators"),
        1
    );
    f.assert_clean();

    // Missing members: read (internal audience = owning org) is rejected;
    // write permissions warn.
    let f = fx(Mode::App);
    let mut inst = body_of(&f, "app", "/orgs/acme/installation");
    inst["permissions"] =
        serde_json::json!({"contents": "write", "metadata": "read", "administration": "write"});
    f.t.get("app", "/orgs/acme/installation", json(200, inst));
    let rep = f.validate().unwrap();
    assert!(!rep.accepted);
    assert!(
        rep.rejections.iter().any(|r| r.contains("members")),
        "{rep:?}"
    );
    assert!(
        rep.warnings.iter().any(|w| w.contains("write or admin")),
        "{rep:?}"
    );

    // The narrowed token cannot read collaborators (inferred 403, Q8).
    let f = fx(Mode::App);
    f.t.get(
        "inst-acme",
        "/repos/acme/app/collaborators?per_page=1&page=1",
        json(
            403,
            serde_json::json!({"message": "Resource not accessible by integration"}),
        ),
    );
    let rep = f.validate().unwrap();
    assert!(!rep.accepted);
    assert!(
        rep.rejections
            .iter()
            .any(|r| r.contains("downscope_token = false")),
        "{rep:?}"
    );

    // Installation account mismatch is a rejection at validation.
    let f = fx(Mode::App);
    let mut inst = body_of(&f, "app", "/orgs/tools/installation");
    inst["account"]["id"] = 100.into();
    f.t.get("app", "/orgs/tools/installation", json(200, inst));
    let rep = f.validate().unwrap();
    assert!(!rep.accepted, "{rep:?}");

    // Declared as a PAT but configured as an App.
    let f = fx(Mode::App);
    let mut r = f.record();
    r.kind = CredKind::Pat;
    assert!(!block_on(f.host.validate_credential(&r)).unwrap().accepted);
    r.kind = CredKind::HttpPassword;
    assert!(!block_on(f.host.validate_credential(&r)).unwrap().accepted);
    assert!(f.t.log().is_empty(), "refused before any request");
}

#[test]
fn pat_validation() {
    let f = fx(Mode::Pat);
    let m = meta_at("1001", "gh/acme/app");
    f.host.remember(&m);
    // Before validation the git username is unknown.
    assert_eq!(
        f.host.git_cred_for(&m, &f.id).unwrap_err().class(),
        ErrorClass::CredentialFailure
    );
    let rep = f.validate().unwrap();
    assert!(rep.accepted, "{rep:?}");
    assert!(
        rep.warnings
            .iter()
            .any(|w| w.contains("GitHub App is recommended"))
    );
    assert!(f.host.git_cred_for(&m, &f.id).unwrap().is_some());
    assert_eq!(f.t.count("pat GET /repos/acme/app/collaborators"), 1);
    assert_eq!(f.t.count("pat GET /repos/tools/lib/collaborators"), 1);
    f.assert_clean();

    // SAML SSO not authorised (F45): a rejection naming SSO.
    let f = fx(Mode::Pat);
    f.t.get(
        "pat",
        "/orgs/acme",
        with_headers(
            403,
            &[(
                "x-github-sso",
                "required; url=https://github.example.test/orgs/acme/sso",
            )],
            serde_json::json!({"message": "Resource protected by organization SAML enforcement."}),
        ),
    );
    let rep = f.validate().unwrap();
    assert!(!rep.accepted);
    assert!(rep.rejections.iter().any(|r| r.contains("SSO")), "{rep:?}");
    // The same during a listing is a credential failure, never gone.
    let f = fx(Mode::Pat);
    f.t.get(
        "pat",
        "/orgs/acme",
        with_headers(
            403,
            &[("x-github-sso", "required")],
            serde_json::json!({"message": "x"}),
        ),
    );
    assert_eq!(class(f.list()), ErrorClass::CredentialFailure);

    // A bad token.
    let f = fx(Mode::Pat);
    f.t.get(
        "pat",
        "/user",
        json(401, serde_json::json!({"message": "Bad credentials"})),
    );
    assert_eq!(class(f.validate()), ErrorClass::CredentialFailure);

    // The org pin is checked at validation.
    let f = fx(Mode::Pat);
    f.t.get(
        "pat",
        "/orgs/tools",
        json(200, serde_json::json!({"login": "tools", "id": 7})),
    );
    let rep = f.validate().unwrap();
    assert!(
        !rep.accepted && rep.rejections.iter().any(|r| r.contains("re-register")),
        "{rep:?}"
    );
}

/// No request ever leaves the configured origin, and no response URL is
/// ever requested.
#[test]
fn nothing_follows_body_urls() {
    let f = fx(Mode::App);
    f.list().unwrap();
    f.get("1001").unwrap();
    f.prs("1001").unwrap();
    f.validate().unwrap();
    let paths: BTreeSet<String> =
        f.t.log()
            .into_iter()
            .map(|(_, r)| r.path_and_query)
            .collect();
    assert!(
        paths
            .iter()
            .all(|p| !p.contains("organizations") && !p.contains("repositories/"))
    );
    f.assert_clean();
}

// ===========================================================================
// Slice 2: permissions (§7), webhooks (§9), the readers table.
// ===========================================================================

fn hid(id: &str) -> HostRepoId {
    HostRepoId::new(id).unwrap()
}

fn rkey(id: &str) -> RepoKey {
    RepoKey::new(HostId::new("gh").unwrap(), hid(id))
}

fn set(v: &[&str]) -> BTreeSet<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn accounts(s: &PermSnapshot) -> BTreeSet<String> {
    s.grants
        .iter()
        .filter_map(|g| match &g.subject {
            Subject::Account(a) => Some(a.clone()),
            _ => None,
        })
        .collect()
}

fn pseudo(s: &PermSnapshot) -> Vec<Subject> {
    s.grants
        .iter()
        .filter(|g| !matches!(g.subject, Subject::Account(_)))
        .map(|g| g.subject.clone())
        .collect()
}

fn losses(s: &PermSnapshot) -> Vec<String> {
    s.lossy
        .iter()
        .map(|l| match l {
            LossReason::Other(o) => o.clone(),
            o => format!("{o:?}"),
        })
        .collect()
}

/// The sync identity's label for an organisation.
fn lab(mode: Mode, org: &str) -> String {
    match mode {
        Mode::App => format!("inst-{org}"),
        Mode::Pat => "pat".into(),
    }
}

fn collab(org: &str, name: &str, page: u32) -> String {
    format!("/repos/{org}/{name}/collaborators?affiliation=all&per_page=2&page={page}")
}

fn members(org: &str, page: u32) -> String {
    format!("/orgs/{org}/members?role=all&per_page=2&page={page}")
}

impl Fx {
    fn perms(&self, id: &str) -> Result<PermSnapshot, HostError> {
        block_on(self.host.sync_perms_repo(&self.id, &hid(id)))
    }
    fn user(&self, u: &str) -> Result<PermSnapshot, HostError> {
        let acct = USER_TOKENS.iter().find(|(n, _)| *n == u).unwrap().1;
        block_on(self.host.sync_perms_user(&UserCredHandle {
            identity: IdentityId(format!("user-{u}")),
            account: HostAccount {
                host: HostId::new("gh").unwrap(),
                account: acct.to_string(),
            },
        }))
    }
    /// Answer `path` (as `label`) with the stand's array, edited.
    fn edit_rows(&self, label: &str, path: &str, edit: impl FnOnce(&mut Vec<serde_json::Value>)) {
        let mut r = stand_response(self, label, path);
        let mut v: Vec<serde_json::Value> = serde_json::from_slice(&r.body).unwrap();
        edit(&mut v);
        r.body = serde_json::to_vec(&v).unwrap();
        self.t.get(label, path, Ok(r));
    }
    fn since(&self, n: usize) -> Vec<String> {
        self.t.paths()[n..].to_vec()
    }
}

/// §7.2: the bracketed read (repository, every collaborator page,
/// repository), with `affiliation=all` and **no `permission` parameter**
/// (R2): the strict replay would miss a request carrying one, and the query
/// is checked too. Owners, team and child-team members and the outside
/// collaborator all arrive as account rows.
#[test]
fn repo_perms_read_every_collaborator_without_a_permission_filter() {
    for mode in [Mode::App, Mode::Pat] {
        let f = fx(mode);
        f.list().unwrap();
        let n = f.t.log().len();
        let s = f.perms("1001").unwrap();
        assert_eq!(accounts(&s), set(&["9", "11", "12", "13", "15"]));
        assert!(pseudo(&s).is_empty(), "private: rows only");
        assert!(s.complete && s.lossy.is_empty(), "{:?}", s.lossy);
        assert_eq!(s.visibility, Some(Visibility::Private));
        assert_eq!(s.as_of, UnixMillis(NOW));
        assert_eq!(s.scope, SnapshotScope::Repo { repo: rkey("1001") });
        let l = lab(mode, "acme");
        assert_eq!(
            f.since(n),
            vec![
                format!("{l} GET /repos/acme/app"),
                format!("{l} GET {}", collab("acme", "app", 1)),
                format!("{l} GET {}", collab("acme", "app", 2)),
                format!("{l} GET {}", collab("acme", "app", 3)),
                format!("{l} GET /repos/acme/app"),
            ]
        );
        for (_, r) in f.t.log() {
            if r.path_and_query.contains("/collaborators?affiliation") {
                let q = query_of(&r.path_and_query);
                assert!(!q.iter().any(|(k, _)| k == "permission"), "R2: {q:?}");
                assert!(q.contains(&("affiliation".into(), "all".into())));
            }
        }
        f.assert_clean();
    }
}

/// A row grants only with `permissions.pull == true`: `pull: false` grants
/// nothing even with `push: true`; a row without `permissions` grants
/// nothing and is disclosed; a repeated id or a non-positive id fails.
#[test]
fn collaborator_rows_grant_only_on_pull() {
    for mode in [Mode::App, Mode::Pat] {
        let l = lab(mode, "acme");
        let f = fx(mode);
        f.list().unwrap();
        f.edit_rows(&l, &collab("acme", "app", 2), |v| {
            v[0]["permissions"]["pull"] = false.into(); // bob, push: true
            v[1].as_object_mut().unwrap().remove("permissions"); // carol
        });
        let s = f.perms("1001").unwrap();
        assert_eq!(accounts(&s), set(&["9", "11", "15"]));
        assert!(!s.complete);
        assert_eq!(losses(&s), [loss::PERMISSIONS_MISSING]);

        let f = fx(mode);
        f.list().unwrap();
        f.edit_rows(&l, &collab("acme", "app", 3), |v| v[0]["id"] = 11.into());
        assert_eq!(class(f.perms("1001")), ErrorClass::Transient);

        let f = fx(mode);
        f.list().unwrap();
        f.edit_rows(&l, &collab("acme", "app", 3), |v| v[0]["id"] = 0.into());
        assert_eq!(class(f.perms("1001")), ErrorClass::Protocol);
    }
}

/// §7.2 step 3 / L2, L8: a different id, a changed visibility or a
/// redirect on the second repository read discards the whole read (after
/// every collaborator page was read). A 404 on the first read is
/// unconfirmed gone and reads no collaborator.
#[test]
fn bracket_discards_on_id_or_visibility_change() {
    for mode in [Mode::App, Mode::Pat] {
        let l = lab(mode, "acme");
        let base = body_of(&fx(mode), &l, "/repos/acme/app");
        let mut other = base.clone();
        other["id"] = 1002.into();
        let mut public = base.clone();
        public["private"] = false.into();
        public["visibility"] = "public".into();
        let mut internal = base.clone();
        internal["visibility"] = "internal".into();
        let r301 = || {
            Ok(Response {
                status: 301,
                headers: vec![("location".into(), format!("{API}/repositories/1001"))],
                body: vec![],
            })
        };
        let cases: Vec<(&str, Answer)> = vec![
            ("id changed", json(200, other)),
            ("visibility widened", json(200, public)),
            ("visibility changed", json(200, internal)),
            ("redirect", r301()),
            (
                "refused redirect",
                Err(TransportError::Refused("redirect status 301".into())),
            ),
        ];
        for (what, a) in cases {
            let f = fx(mode);
            f.list().unwrap();
            f.t.once_nth(Method::Get, &l, "/repos/acme/app", 1, a);
            let e = f.perms("1001").unwrap_err();
            assert_eq!(e.class(), ErrorClass::Transient, "{what}: {e}");
            assert_eq!(f.t.count(&collab("acme", "app", 3)), 1, "{what}");
        }
        let f = fx(mode);
        f.list().unwrap();
        f.t.get(
            &l,
            "/repos/acme/app",
            json(404, serde_json::json!({"message": "Not Found"})),
        );
        assert_eq!(class(f.perms("1001")), ErrorClass::ResourceGoneUnconfirmed);
        assert_eq!(f.t.count("collaborators"), 0);
        // An unknown id is Transient (location unknown), never gone.
        assert_eq!(class(f.perms("5555")), ErrorClass::Transient);
    }
}

/// 403/404 on the collaborator listing (any page) is `PermsUnreadable`
/// (the repo becomes unsynced, never an empty snapshot); 401 is a
/// credential failure (R5); a rate limit there is `Throttled` (L1).
#[test]
fn unreadable_collaborators_never_commit_empty() {
    for mode in [Mode::App, Mode::Pat] {
        let l = lab(mode, "acme");
        for (page, status) in [(1, 403), (1, 404), (2, 403)] {
            let f = fx(mode);
            f.list().unwrap();
            f.t.get(
                &l,
                &collab("acme", "app", page),
                json(status, serde_json::json!({"message": "Must have push access to view repository collaborators."})),
            );
            assert_eq!(
                class(f.perms("1001")),
                ErrorClass::PermsUnreadable,
                "{page} {status}"
            );
        }
        for (marker, a) in rate_limited_answers() {
            let f = fx(mode);
            f.list().unwrap();
            f.t.get(&l, &collab("acme", "app", 2), a);
            assert_eq!(class(f.perms("1001")), ErrorClass::Throttled, "{marker}");
        }
    }
    let f = fx(Mode::Pat);
    f.list().unwrap();
    f.t.get(
        "pat",
        &collab("acme", "app", 1),
        json(401, serde_json::json!({"message": "Bad credentials"})),
    );
    assert_eq!(class(f.perms("1001")), ErrorClass::CredentialFailure);
}

/// A private repository with no granting row is committed incomplete with
/// `github_empty_effective`, never as "confirmed: nobody".
#[test]
fn private_without_readers_is_empty_effective() {
    let f = fx(Mode::Pat);
    f.list().unwrap();
    f.t.get(
        "pat",
        &collab("acme", "frozen", 1),
        json(200, serde_json::json!([])),
    );
    let s = f.perms("1005").unwrap();
    assert!(s.grants.is_empty());
    assert!(!s.complete);
    assert_eq!(losses(&s), [loss::EMPTY_EFFECTIVE]);
    // Only pull:false rows: the same.
    let f = fx(Mode::Pat);
    f.list().unwrap();
    f.edit_rows("pat", &collab("acme", "frozen", 1), |v| {
        for r in v.iter_mut() {
            r["permissions"]["pull"] = false.into();
        }
    });
    assert_eq!(losses(&f.perms("1005").unwrap()), [loss::EMPTY_EFFECTIVE]);
}

/// §7.3: public is `Anonymous` on cloud; `AllAuthenticated` on a server
/// unless `anonymous_public` (refused on cloud).
#[test]
fn public_audience_by_deployment() {
    let server = GitHubConfig {
        deployment: Deployment::Server,
        ..cfg()
    };
    for (c, want) in [
        (cfg(), Subject::Anonymous),
        (server.clone(), Subject::AllAuthenticated),
        (
            GitHubConfig {
                anonymous_public: true,
                ..server
            },
            Subject::Anonymous,
        ),
    ] {
        for mode in [Mode::App, Mode::Pat] {
            let f = fx_with(mode, c.clone(), PKCS1);
            f.list().unwrap();
            let s = f.perms("1002").unwrap();
            assert_eq!(
                pseudo(&s),
                std::slice::from_ref(&want),
                "{:?}",
                c.deployment
            );
            assert_eq!(accounts(&s), set(&["9", "11", "12"]));
            assert!(s.complete);
            assert_eq!(s.visibility, Some(Visibility::Public));
            f.assert_clean();
        }
    }
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("pat");
    std::fs::write(&p, "pat-token").unwrap();
    std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let e = GitHubHost::new(
        HostId::new("gh").unwrap(),
        Arc::new(Seq::new()),
        BTreeMap::from([(
            IdentityId("pat".into()),
            GitHubIdentity {
                secret: SecretRef::File(p),
                cred: GhCred::Pat,
                role: GhRole::Sync,
                account_id: None,
            },
        )]),
        GitHubConfig {
            anonymous_public: true,
            ..cfg()
        },
    )
    .unwrap_err();
    assert_eq!(e.class(), ErrorClass::Protocol);
}

/// §7.3, L5: an internal repository grants the listed rows plus the owning
/// organisation's members, never the outside collaborator (erin, 15) or a
/// member of another organisation (frank, 16), and is always disclosed as
/// `github_internal_audience`. `listed` mode reads no member list.
#[test]
fn internal_audience_is_the_owning_org_only() {
    for mode in [Mode::App, Mode::Pat] {
        let l = lab(mode, "acme");
        let f = fx(mode);
        f.list().unwrap();
        let s = f.perms("1003").unwrap();
        assert_eq!(accounts(&s), set(&["9", "11", "12", "13", "14"]));
        assert!(pseudo(&s).is_empty(), "never AllAuthenticated for internal");
        assert!(!accounts(&s).contains("15") && !accounts(&s).contains("16"));
        assert!(!s.complete);
        assert_eq!(losses(&s), [loss::INTERNAL_AUDIENCE]);
        assert_eq!(s.visibility, Some(Visibility::Internal));
        assert_eq!(f.t.count(&format!("{l} GET /orgs/acme/members")), 3);
        f.assert_clean();
        // Members are not read for private or public repositories.
        f.perms("1001").unwrap();
        f.perms("1002").unwrap();
        assert_eq!(f.t.count("/members"), 3);

        // An outside collaborator (erin) or a member of the other
        // organisation (frank) listed without `pull` reads nothing, in
        // either mode: rows grant on `pull` alone, and the member list is
        // the owning organisation's. (The page holds two rows; alice's is
        // replaced, and she still reads as a member.)
        for who in [15, 16] {
            let no_pull = |v: &mut Vec<serde_json::Value>| {
                v[1] = serde_json::json!({
                    "id": who,
                    "permissions": {"pull": false, "push": true, "admin": false}
                });
            };
            let f = fx(mode);
            f.list().unwrap();
            f.edit_rows(&l, &collab("acme", "handbook", 1), no_pull);
            let s = f.perms("1003").unwrap();
            assert_eq!(accounts(&s), set(&["9", "11", "12", "13", "14"]), "{who}");
            let f = fx_with(
                mode,
                GitHubConfig {
                    internal_audience: InternalAudience::Listed,
                    ..cfg()
                },
                PKCS1,
            );
            f.list().unwrap();
            f.edit_rows(&l, &collab("acme", "handbook", 1), no_pull);
            let s = f.perms("1003").unwrap();
            assert_eq!(accounts(&s), set(&["9"]), "{who}");
        }

        // `listed`: the rows only.
        let f = fx_with(
            mode,
            GitHubConfig {
                internal_audience: InternalAudience::Listed,
                ..cfg()
            },
            PKCS1,
        );
        f.list().unwrap();
        let s = f.perms("1003").unwrap();
        assert_eq!(accounts(&s), set(&["9", "11"]));
        assert_eq!(losses(&s), [loss::INTERNAL_AUDIENCE]);
        assert_eq!(f.t.count("/members"), 0);

        // The member list refused: fall back to the rows, disclosed.
        for status in [403, 404] {
            let f = fx(mode);
            f.list().unwrap();
            f.t.get(
                &l,
                &members("acme", 1),
                json(status, serde_json::json!({"message": "x"})),
            );
            let s = f.perms("1003").unwrap();
            assert_eq!(accounts(&s), set(&["9", "11"]));
            assert_eq!(
                losses(&s),
                [loss::INTERNAL_AUDIENCE, loss::MEMBERS_UNREADABLE]
            );
        }
        // A rate limit or a failure mid-list is never the fallback.
        for (what, a) in [
            ("throttled", rate_limited_answers().remove(0).1),
            (
                "502",
                json(502, serde_json::json!({"message": "bad gateway"})),
            ),
        ] {
            let f = fx(mode);
            f.list().unwrap();
            f.t.get(&l, &members("acme", 2), a);
            assert!(f.perms("1003").is_err(), "{what}");
        }
    }
}

/// R4: the member list is read once per round and the internal snapshot is
/// dated by that read: a later sync in the same round is dated no later
/// than the member-list read (strictly before its own start); a new round
/// reads the list again.
#[test]
fn internal_as_of_is_no_later_than_the_member_read() {
    let f = fx(Mode::App);
    f.t.ticking(f.clock.clone());
    f.list().unwrap();
    f.host.begin_perm_round();
    let s1 = f.perms("1003").unwrap();
    let (read_at, ids) = block_on(f.host.org_members(&f.id, 0)).unwrap();
    assert!(ids.is_some());
    assert!(s1.as_of <= read_at);
    let t2 = f.clock.load(Ordering::SeqCst);
    let s2 = f.perms("1003").unwrap();
    assert_eq!(f.t.count("/orgs/acme/members"), 3, "one read per round");
    assert_eq!(s2.as_of, read_at, "dated by the member read");
    assert!(s2.as_of.0 < t2, "earlier than its own start");
    // A private repo of the same round is dated by its own start.
    let t3 = f.clock.load(Ordering::SeqCst);
    assert_eq!(f.perms("1001").unwrap().as_of.0, t3);
    // A new round reads the list again and dates by the new read.
    f.host.begin_perm_round();
    let t4 = f.clock.load(Ordering::SeqCst);
    let s4 = f.perms("1003").unwrap();
    assert_eq!(f.t.count("/orgs/acme/members"), 6);
    assert!(s4.as_of.0 >= t4);
    // Without a new round, a list older than the backstop is read again.
    f.clock.fetch_add(16 * 60_000, Ordering::SeqCst);
    let f2 = fx(Mode::Pat);
    f2.list().unwrap();
    f2.perms("1003").unwrap();
    f2.clock.fetch_add(16 * 60_000, Ordering::SeqCst);
    f2.perms("1003").unwrap();
    assert_eq!(f2.t.count("/orgs/acme/members"), 6);
}

// ---- user-centric (§7.5) ---------------------------------------------------

/// Both listing modes: the identity check first, then the App's
/// installation per organisation or `/user/repos` filtered to the pinned
/// organisations. Grants equal what the repo-centric sync gives that user
/// on private repositories.
#[test]
fn user_listing_both_modes() {
    for mode in [Mode::App, Mode::Pat] {
        let f = fx(mode);
        f.list().unwrap();
        let n = f.t.log().len();
        let s = f.user("alice").unwrap();
        assert!(s.complete, "{:?}", s.lossy);
        let units: BTreeSet<String> = s
            .grants
            .iter()
            .map(|g| g.unit.repo().repo.as_str().to_string())
            .collect();
        assert_eq!(
            units,
            set(&["1001", "1002", "1003", "1004", "1005", "1006", "2001"])
        );
        assert!(
            s.grants
                .iter()
                .all(|g| g.subject == Subject::Account("11".into()))
        );
        assert_eq!(f.since(n)[0], "user-alice GET /user");
        assert!(f.since(n).iter().all(|p| p.starts_with("user-alice ")));
        // erin, the outside collaborator: acme/app only.
        let s = f.user("erin").unwrap();
        assert!(s.complete);
        assert_eq!(
            s.grants
                .iter()
                .map(|g| g.unit.repo().repo.as_str().to_string())
                .collect::<Vec<_>>(),
            ["1001"]
        );
        // The personal repositories of the PAT listing are not discovered.
        assert!(f.host.take_discovered().is_empty());
        f.assert_clean();
    }
}

#[test]
fn user_listing_identity_and_completeness() {
    // A token that answers for another account is refused.
    let f = fx(Mode::App);
    f.list().unwrap();
    f.t.get(
        "user-alice",
        "/user",
        json(200, serde_json::json!({"login": "alice", "id": 15})),
    );
    assert_eq!(class(f.user("alice")), ErrorClass::CredentialFailure);
    assert_eq!(f.t.count("/user/installations"), 0);
    // A handle whose account is not the token's bound account.
    let e = block_on(f.host.sync_perms_user(&UserCredHandle {
        identity: IdentityId("user-alice".into()),
        account: HostAccount {
            host: HostId::new("gh").unwrap(),
            account: "15".into(),
        },
    }))
    .unwrap_err();
    assert_eq!(e.class(), ErrorClass::CredentialFailure);
    // The sync identity is not a user token.
    let e = block_on(f.host.sync_perms_user(&UserCredHandle {
        identity: f.id.id.clone(),
        account: HostAccount {
            host: HostId::new("gh").unwrap(),
            account: "11".into(),
        },
    }))
    .unwrap_err();
    assert_eq!(e.class(), ErrorClass::CredentialFailure);
    // App mode before the inventory: installations unknown, no request.
    let f = fx(Mode::App);
    assert_eq!(class(f.user("alice")), ErrorClass::Transient);
    assert!(f.t.log().is_empty());
    // A 401 on the user's token is that user's credential failure.
    let f = fx(Mode::Pat);
    f.t.get(
        "user-alice",
        "/user",
        json(401, serde_json::json!({"message": "Bad credentials"})),
    );
    assert_eq!(class(f.user("alice")), ErrorClass::CredentialFailure);

    // SSO partial results (F45) on a 200: incomplete.
    let f = fx(Mode::Pat);
    f.list().unwrap();
    let p1 = "/user/repos?affiliation=owner,collaborator,organization_member&sort=created&direction=asc&per_page=2&page=1";
    let mut r = stand_response(&f, "user-alice", p1);
    r.headers.push((
        "x-github-sso".into(),
        "partial-results; organizations=21955855,20582480".into(),
    ));
    f.t.get("user-alice", p1, Ok(r));
    let s = f.user("alice").unwrap();
    assert!(!s.complete);
    assert_eq!(losses(&s), [loss::SSO_PARTIAL]);

    // An unknown repository is a discovery hint, never a grant.
    let f = fx(Mode::App);
    f.list().unwrap();
    let ip = "/user/installations/501/repositories?per_page=2&page=1";
    let mut r = stand_response(&f, "user-erin", ip);
    let mut v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
    v["repositories"][0]["id"] = 1099.into();
    r.body = serde_json::to_vec(&v).unwrap();
    f.t.get("user-erin", ip, Ok(r));
    let s = f.user("erin").unwrap();
    assert!(s.grants.is_empty());
    assert_eq!(losses(&s), [loss::UNKNOWN_LISTED]);
    assert_eq!(f.host.take_discovered(), BTreeSet::from([hid("1099")]));

    // A refused organisation: its repositories are not granted (the
    // earlier user-scope grants there are retracted), incomplete.
    for response in [
        json(403, serde_json::json!({"message": "Forbidden"})),
        with_headers(
            403,
            &[("x-github-sso", "required")],
            serde_json::json!({"message": "SSO required"}),
        ),
    ] {
        let f = fx(Mode::App);
        f.list().unwrap();
        f.t.get(
            "user-alice",
            "/user/installations/502/repositories?per_page=2&page=1",
            response,
        );
        let s = f.user("alice").unwrap();
        assert!(!s.complete);
        assert!(
            !s.grants
                .iter()
                .any(|g| g.unit.repo().repo.as_str() == "2001")
        );
        assert_eq!(s.grants.len(), 6);
        assert_eq!(losses(&s), [loss::ORG_REFUSED]);
    }

    // A count that disagrees with the rows: incomplete.
    let f = fx(Mode::App);
    f.list().unwrap();
    let mut r = stand_response(&f, "user-erin", ip);
    let mut v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
    v["total_count"] = 2.into();
    r.body = serde_json::to_vec(&v).unwrap();
    f.t.get("user-erin", ip, Ok(r));
    assert_eq!(losses(&f.user("erin").unwrap()), [loss::COUNT_MISMATCH]);

    // A row of another organisation inside an installation listing.
    let f = fx(Mode::App);
    f.list().unwrap();
    let mut r = stand_response(&f, "user-erin", ip);
    let mut v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
    v["repositories"][0]["owner"]["id"] = 200.into();
    r.body = serde_json::to_vec(&v).unwrap();
    f.t.get("user-erin", ip, Ok(r));
    assert_eq!(class(f.user("erin")), ErrorClass::Protocol);
}

/// §7.5: each user call is charged to that user's own cap; beyond it the
/// user is `Throttled` and no request is sent.
#[test]
fn user_cap_is_per_user() {
    let f = fx_with(
        Mode::Pat,
        GitHubConfig {
            user_calls_per_hour: 6,
            ..cfg()
        },
        PKCS1,
    );
    f.list().unwrap();
    // alice: /user + 4 pages = 5 calls.
    f.user("alice").unwrap();
    let before = f.t.log().len();
    let e = f.user("alice").unwrap_err();
    match &e {
        HostError::Throttled { bucket, .. } => assert_eq!(bucket.0, "user-rest:user-alice"),
        e => panic!("{e}"),
    }
    assert_eq!(f.t.log().len(), before + 1, "stopped at the cap");
    // erin has her own allowance.
    f.user("erin").unwrap();
    // An hour later alice may list again.
    f.clock.fetch_add(3_600_001, Ordering::SeqCst);
    f.user("alice").unwrap();
}

/// §7.6, R9: deny evidence only for private repositories, from complete
/// listings, against snapshots not newer than the listing; and nothing at
/// all while `user_listing_denies` is at its default.
#[test]
fn deny_evidence_rules() {
    let grants = |id: &str, vis: Visibility, as_of: i64, who: &[&str]| RepoGrants {
        repo: rkey(id),
        visibility: vis,
        as_of: UnixMillis(as_of),
        subjects: who
            .iter()
            .map(|a| Subject::Account(a.to_string()))
            .collect(),
    };
    // erin's listing names only 1001.
    let current = vec![
        grants("1001", Visibility::Private, NOW - 1, &["15"]),
        grants("1005", Visibility::Private, NOW - 1, &["15", "11"]),
        grants("1003", Visibility::Internal, NOW - 1, &["15"]),
        grants("1002", Visibility::Public, NOW - 1, &["15"]),
        grants("1006", Visibility::Private, NOW + 10, &["15"]),
        grants("2001", Visibility::Private, NOW - 1, &["11"]),
    ];
    let f = fx(Mode::App);
    f.list().unwrap();
    let listing = f.user("erin").unwrap();
    assert!(listing.complete);
    assert!(!f.host.user_listing_denies());
    assert!(
        deny_evidence(&f.host, &listing, &current).is_empty(),
        "inert at the default"
    );

    let f = fx_with(
        Mode::App,
        GitHubConfig {
            user_listing_denies: true,
            ..cfg()
        },
        PKCS1,
    );
    f.list().unwrap();
    let listing = f.user("erin").unwrap();
    assert_eq!(
        deny_evidence(&f.host, &listing, &current),
        vec![rkey("1005")]
    );
    let mut partial = listing.clone();
    partial.complete = false;
    partial.lossy = vec![LossReason::Other(loss::SSO_PARTIAL.into())];
    assert!(deny_evidence(&f.host, &partial, &current).is_empty());
}

// ---- hooks (§9) ------------------------------------------------------------

const HOOK_SECRET: &str = "0123456789abcdef0123456789abcdef-hook";

fn hook_target(f: &Fx, secret: &str) -> ReceiverTarget {
    let p = f._dir.path().join(format!("hook-secret-{}", secret.len()));
    std::fs::write(&p, secret).unwrap();
    std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    ReceiverTarget {
        url: stand()["receiver"].as_str().unwrap().into(),
        secret: Some(SecretRef::File(p)),
    }
}

fn gh_sub(secret: &str, dir: &std::path::Path) -> SubEntry {
    let p = dir.join("sub-secret");
    std::fs::write(&p, secret).unwrap();
    std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    SubEntry {
        id: "gh:hook:7001".into(),
        host: HostId::new("gh").unwrap(),
        verifier: verifier(SecretRef::File(p).resolve().unwrap()),
    }
}

/// F58: the documented test vector verifies; SHA-1-only and unsigned
/// deliveries are rejected, as is a SHA-1 digest in the SHA-256 header.
#[test]
fn hook_signature_vector_and_refusals() {
    let secret = "It's a Secret to Everybody";
    let body = b"Hello, World!";
    let sig = "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17";
    assert_eq!(
        format!("sha256={}", sign_hex(secret.as_bytes(), body)),
        sig,
        "the documented vector (docs-example)"
    );
    let host = HostId::new("gh").unwrap();
    let d = tempfile::tempdir().unwrap();
    let sub = gh_sub(secret, d.path());
    let h = |k: &str, v: &str| vec![(k.to_string(), v.to_string())];
    let ok = receive(
        &host,
        Some(&sub),
        &h("X-Hub-Signature-256", sig),
        &body[..],
        Limits::default(),
    );
    assert!(ok.delivery.is_ok());
    let sha1 = "sha1=1d2a2f8fd9b7a5f1f4b8a6d5c0b2a1e8d1b6c3f2";
    for (headers, want) in [
        (h("X-Hub-Signature", sha1), Reject::MissingSignature),
        (vec![], Reject::MissingSignature),
        (h("X-Hub-Signature-256", sha1), Reject::BadSignature),
        (
            h("X-Hub-Signature-256", &sig.replace("7571", "7572")),
            Reject::BadSignature,
        ),
    ] {
        let o = receive(&host, Some(&sub), &headers, &body[..], Limits::default());
        assert_eq!(o.delivery.unwrap_err(), want);
    }
    assert_eq!(HOOK_SIGNATURE_HEADER, "X-Hub-Signature-256");
}

/// `subscribe`: a 32-byte secret at least, an organisation hook with
/// `content_type: json` and `insecure_ssl: "0"`; an App mints a separate
/// token narrowed to `organization_hooks: write` and never touches the
/// cached git token; a 403 leaves the host unmanaged.
#[test]
fn subscribe_creates_an_org_hook() {
    for mode in [Mode::App, Mode::Pat] {
        let l = lab(mode, "acme");
        let f = fx(mode);
        f.list().unwrap();
        let git_token = f.host.cached_token(0);
        if mode == Mode::App {
            f.t.once(
                Method::Post,
                "app",
                "/app/installations/501/access_tokens",
                json(
                    201,
                    serde_json::json!({"token": "ghs_hooks-token", "expires_at": "2027-01-15T09:00:00Z"}),
                ),
            );
        }
        let n = f.t.log().len();
        let scope = SubScope::Group("acme".into());
        let s = block_on(
            f.host
                .subscribe(&f.id, &scope, &hook_target(&f, HOOK_SECRET)),
        )
        .unwrap();
        assert_eq!(s.host_sub_id.as_deref(), Some("7001"));
        assert_eq!(s.id, "gh:hook:7001");
        assert_eq!(s.scope, scope);
        let posts: Vec<(String, Request)> = f.t.log()[n..]
            .iter()
            .filter(|(_, r)| r.method == Method::Post)
            .cloned()
            .collect();
        let (label, hook) = posts.last().unwrap();
        assert_eq!(label, &l);
        if mode == Mode::App {
            assert_eq!(
                hook.header("Authorization").unwrap().expose(),
                "Bearer ghs_hooks-token",
                "hooks use their own token"
            );
        }
        assert_eq!(hook.path_and_query, "/orgs/acme/hooks");
        let b: serde_json::Value = serde_json::from_slice(hook.body.as_ref().unwrap()).unwrap();
        assert_eq!(b["name"], "web");
        assert_eq!(b["config"]["content_type"], "json");
        assert_eq!(b["config"]["insecure_ssl"], "0");
        assert_eq!(b["config"]["secret"], HOOK_SECRET);
        assert_eq!(b["config"]["url"], "https://hooks.example.test/gh/acme");
        assert_eq!(b["events"].as_array().unwrap().len(), 10);
        if mode == Mode::App {
            let (_, mint) = &posts[0];
            let mb: serde_json::Value =
                serde_json::from_slice(mint.body.as_ref().unwrap()).unwrap();
            assert_eq!(
                mb,
                serde_json::json!({"permissions": {"metadata": "read", "organization_hooks": "write"}})
            );
            let now = f.host.cached_token(0).unwrap();
            let was = git_token.as_ref().unwrap();
            assert_eq!(
                (now.expires_at, now.narrowed, now.token.expose()),
                (was.expires_at, was.narrowed, was.token.expose()),
                "the git token is untouched"
            );
        }
        f.assert_clean();
        // A short secret, a non-https URL, an unconfigured organisation:
        // refused before any request.
        let n = f.t.log().len();
        for (scope, target) in [
            (scope.clone(), hook_target(&f, "short")),
            (
                scope.clone(),
                ReceiverTarget {
                    url: "http://hooks.example.test/gh".into(),
                    ..hook_target(&f, HOOK_SECRET)
                },
            ),
            (
                SubScope::Group("other".into()),
                hook_target(&f, HOOK_SECRET),
            ),
            (SubScope::Repo(hid("1001")), hook_target(&f, HOOK_SECRET)),
        ] {
            assert_eq!(
                class(block_on(f.host.subscribe(&f.id, &scope, &target))),
                ErrorClass::Protocol
            );
        }
        assert_eq!(f.t.log().len(), n);
        // 403: unmanaged.
        f.t.once(
            Method::Post,
            &l,
            "/orgs/acme/hooks",
            json(
                403,
                serde_json::json!({"message": "Must have admin rights"}),
            ),
        );
        let e = block_on(
            f.host
                .subscribe(&f.id, &scope, &hook_target(&f, HOOK_SECRET)),
        )
        .unwrap_err();
        assert!(format!("{e}").contains("unmanaged"), "{e}");
    }
    // An App whose installation cannot be granted organization_hooks.
    let f = fx(Mode::App);
    f.t.once(
        Method::Post,
        "app",
        "/app/installations/501/access_tokens",
        json(422, serde_json::json!({"message": "The permissions requested are not granted to this installation."})),
    );
    let e = block_on(f.host.subscribe(
        &f.id,
        &SubScope::Group("acme".into()),
        &hook_target(&f, HOOK_SECRET),
    ))
    .unwrap_err();
    assert!(format!("{e}").contains("unmanaged"), "{e}");
}

#[test]
fn hook_health() {
    for mode in [Mode::App, Mode::Pat] {
        let l = lab(mode, "acme");
        let sub = Subscription {
            id: "gh:hook:7001".into(),
            host: HostId::new("gh").unwrap(),
            host_sub_id: Some("7001".into()),
            scope: SubScope::Group("acme".into()),
            target_url: Some("https://hooks.example.test/gh/acme".into()),
        };
        let health = |edit: Option<Answer>, deliveries: Option<Answer>| {
            let f = fx(mode);
            if let Some(a) = edit {
                f.t.get(&l, "/orgs/acme/hooks/7001", a);
            }
            if let Some(a) = deliveries {
                f.t.get(&l, "/orgs/acme/hooks/7001/deliveries?per_page=30", a);
            }
            block_on(f.host.subscription_health(&f.id, &sub)).unwrap()
        };
        assert_eq!(health(None, None), SubHealth::Healthy);
        let base = body_of(&fx(mode), &l, "/orgs/acme/hooks/7001");
        let with = |f: &dyn Fn(&mut serde_json::Value)| {
            let mut v = base.clone();
            f(&mut v);
            Some(json(200, v))
        };
        assert_eq!(
            health(
                Some(json(404, serde_json::json!({"message": "Not Found"}))),
                None
            ),
            SubHealth::Missing
        );
        assert_eq!(
            health(Some(json(403, serde_json::json!({"message": "x"}))), None),
            SubHealth::Unmanaged
        );
        assert_eq!(
            health(with(&|v| v["active"] = false.into()), None),
            SubHealth::Disabled { by_host: false }
        );
        for (what, edit) in [
            (
                "url",
                &(|v: &mut serde_json::Value| {
                    v["config"]["url"] = "https://elsewhere.example.test/".into()
                }) as &dyn Fn(&mut serde_json::Value),
            ),
            ("content type", &|v: &mut serde_json::Value| {
                v["config"]["content_type"] = "form".into()
            }),
            ("insecure_ssl", &|v: &mut serde_json::Value| {
                v["config"]["insecure_ssl"] = "1".into()
            }),
            ("insecure_ssl missing", &|v: &mut serde_json::Value| {
                v["config"].as_object_mut().unwrap().remove("insecure_ssl");
            }),
            ("events", &|v: &mut serde_json::Value| {
                v["events"] = serde_json::json!(["push"])
            }),
        ] {
            assert!(
                matches!(health(with(edit), None), SubHealth::Degraded(_)),
                "{what}"
            );
        }
        // insecure_ssl as the number 0 is fine.
        assert_eq!(
            health(with(&|v| v["config"]["insecure_ssl"] = 0.into()), None),
            SubHealth::Healthy
        );
        // Recent failed deliveries are reported.
        let failed = json(
            200,
            serde_json::json!([{"id": 1, "status_code": 200}, {"id": 2, "status_code": 502}]),
        );
        assert!(matches!(health(None, Some(failed)), SubHealth::Degraded(m) if m.contains("502")));
    }
}

fn delivery(event: Option<&str>, body: serde_json::Value) -> Delivery {
    let mut headers = vec![("X-GitHub-Delivery".to_string(), "d-1".to_string())];
    if let Some(e) = event {
        headers.push(("X-GitHub-Event".into(), e.into()));
    }
    Delivery {
        subscription: "s".into(),
        headers,
        body_prefix: serde_json::to_vec(&body).unwrap(),
        truncated: false,
    }
}

/// §9.3, row by row.
#[test]
fn parse_hint_table() {
    let f = fx(Mode::Pat);
    let unparsed = vec![Hint::Unparsed {
        subscription: "s".into(),
    }];
    let repo = serde_json::json!({"id": 1001, "name": "app", "full_name": "acme/app"});
    let refs = vec![Hint::Refs { repo: hid("1001") }];
    let life = vec![Hint::RepoLifecycle { repo: hid("1001") }];
    let acl = vec![Hint::Acl { repo: hid("1001") }];
    let cases: Vec<(Option<&str>, serde_json::Value, Vec<Hint>)> = vec![
        (
            Some("push"),
            serde_json::json!({"ref": "refs/heads/main", "before": "0".repeat(40), "after": "f".repeat(40), "repository": repo, "pusher": {"name": "alice"}}),
            refs.clone(),
        ),
        (
            Some("create"),
            serde_json::json!({"ref": "v1", "ref_type": "tag", "repository": repo}),
            refs.clone(),
        ),
        (
            Some("delete"),
            serde_json::json!({"ref": "x", "repository": repo}),
            refs.clone(),
        ),
        (
            Some("pull_request"),
            serde_json::json!({"action": "synchronize", "number": 3, "repository": repo}),
            refs.clone(),
        ),
        (
            Some("repository"),
            serde_json::json!({"action": "privatized", "repository": repo}),
            life.clone(),
        ),
        (
            Some("repository"),
            serde_json::json!({"action": "deleted", "repository": repo}),
            life.clone(),
        ),
        (
            Some("repository"),
            serde_json::json!({"action": "renamed", "repository": repo, "changes": {"repository": {"name": {"from": "old"}}}}),
            life.clone(),
        ),
        (
            Some("public"),
            serde_json::json!({"repository": repo}),
            life.clone(),
        ),
        (
            Some("member"),
            serde_json::json!({"action": "removed", "member": {"id": 15, "login": "erin"}, "repository": repo}),
            acl.clone(),
        ),
        (
            Some("team_add"),
            serde_json::json!({"team": {"id": 5}, "repository": repo}),
            acl.clone(),
        ),
        (
            Some("team"),
            serde_json::json!({"action": "added_to_repository", "team": {"id": 5}, "repository": repo}),
            acl.clone(),
        ),
        (
            Some("team"),
            serde_json::json!({"action": "removed_from_repository", "team": {"id": 5}, "repository": repo}),
            acl.clone(),
        ),
        (
            Some("team"),
            serde_json::json!({"action": "edited", "team": {"id": 5}}),
            vec![Hint::AclHost],
        ),
        (
            Some("team"),
            serde_json::json!({"action": "deleted", "team": {"id": 5}}),
            vec![Hint::AclHost],
        ),
        (
            Some("membership"),
            serde_json::json!({"action": "removed", "scope": "team", "member": {"id": 13, "login": "carol"}, "team": {"id": 5}}),
            vec![Hint::Membership {
                subject: "13".into(),
            }],
        ),
        (
            Some("organization"),
            serde_json::json!({"action": "member_removed", "membership": {"user": {"id": 14, "login": "dave"}, "state": "active"}}),
            vec![Hint::Membership {
                subject: "14".into(),
            }],
        ),
        (
            Some("organization"),
            serde_json::json!({"action": "member_added", "membership": {"user": {"id": 16, "login": "frank"}}}),
            vec![Hint::Membership {
                subject: "16".into(),
            }],
        ),
        (
            Some("organization"),
            serde_json::json!({"action": "member_invited", "invitation": {"login": "x"}}),
            vec![],
        ),
        (
            Some("organization"),
            serde_json::json!({"action": "renamed"}),
            vec![Hint::AclHost],
        ),
        (
            Some("installation"),
            serde_json::json!({"action": "suspend", "installation": {"id": 501}}),
            vec![Hint::AclHost],
        ),
        (
            Some("installation_repositories"),
            serde_json::json!({"action": "added", "repositories_added": [{"id": 1001}, {"id": 2001}], "repositories_removed": []}),
            vec![
                Hint::RepoLifecycle { repo: hid("1001") },
                Hint::RepoLifecycle { repo: hid("2001") },
            ],
        ),
        (
            Some("ping"),
            serde_json::json!({"zen": "Keep it logically awesome.", "hook_id": 7001}),
            vec![],
        ),
        (
            Some("star"),
            serde_json::json!({"action": "created", "repository": repo}),
            refs.clone(),
        ),
        (
            Some("star"),
            serde_json::json!({"action": "created"}),
            vec![],
        ),
        (Some("push"), serde_json::json!({"ref": "x"}), vec![]),
        // Malformed ids are never guessed at.
        (
            Some("push"),
            serde_json::json!({"repository": {"id": "1001"}}),
            unparsed.clone(),
        ),
        (
            Some("push"),
            serde_json::json!({"repository": {"id": -1}}),
            unparsed.clone(),
        ),
        (
            Some("repository"),
            serde_json::json!({"action": "created"}),
            unparsed.clone(),
        ),
        (
            Some("membership"),
            serde_json::json!({"member": {"id": "x"}}),
            unparsed.clone(),
        ),
        (
            Some("installation_repositories"),
            serde_json::json!({"repositories_added": [{"name": "x"}], "repositories_removed": []}),
            unparsed.clone(),
        ),
        (
            None,
            serde_json::json!({"repository": repo}),
            unparsed.clone(),
        ),
        (Some("push"), serde_json::json!([1, 2]), unparsed.clone()),
    ];
    for (event, body, want) in cases {
        assert_eq!(
            f.host.parse_hint(&delivery(event, body.clone())),
            want,
            "{event:?} {body}"
        );
    }
    // More listed repositories than the cap: poll the subscription.
    let many: Vec<serde_json::Value> = (1..=257).map(|i| serde_json::json!({"id": i})).collect();
    assert_eq!(
        f.host.parse_hint(&delivery(
            Some("installation_repositories"),
            serde_json::json!({"repositories_added": many, "repositories_removed": []})
        )),
        unparsed
    );
    // A truncated body is unparsed.
    let mut d = delivery(Some("push"), serde_json::json!({"repository": repo}));
    d.truncated = true;
    assert_eq!(f.host.parse_hint(&d), unparsed);
    // Replays are counted.
    assert!(f.host.delivery_stats().replays > 0);
    assert!(f.host.delivery_stats().dropped >= 3);
}

/// S2: no hint ever carries a value taken from `ref`, `before`, `after`, a
/// login, a name or a URL. Numeric sentinels (logins and refs can be all
/// digits), placed in every event shape, seeded.
#[test]
fn hints_never_carry_payload_values() {
    use rand::{Rng, SeedableRng};
    let f = fx(Mode::Pat);
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(0x6769_7468_7562);
    let events = [
        "push",
        "create",
        "delete",
        "pull_request",
        "repository",
        "public",
        "member",
        "team_add",
        "team",
        "membership",
        "organization",
        "installation",
        "installation_repositories",
        "ping",
        "star",
    ];
    let actions = [
        "added",
        "removed",
        "edited",
        "member_added",
        "member_removed",
        "added_to_repository",
        "removed_from_repository",
        "renamed",
        "created",
    ];
    for _ in 0..2000 {
        // Ids come from 1..1000; sentinels from a disjoint range.
        let id = |rng: &mut rand_chacha::ChaCha8Rng| rng.random_range(1..1000i64);
        let sentinel =
            |rng: &mut rand_chacha::ChaCha8Rng| rng.random_range(500_000..900_000i64).to_string();
        let s: Vec<String> = (0..8).map(|_| sentinel(&mut rng)).collect();
        let body = serde_json::json!({
            "action": actions[rng.random_range(0..actions.len())],
            "ref": s[0], "before": s[1], "after": s[2],
            "repository": {"id": id(&mut rng), "name": s[3], "full_name": format!("{}/{}", s[4], s[3]), "clone_url": format!("https://x.test/{}", s[5])},
            "member": {"id": id(&mut rng), "login": s[6]},
            "membership": {"user": {"id": id(&mut rng), "login": s[7]}},
            "sender": {"id": id(&mut rng), "login": s[6]},
            "pusher": {"name": s[7]},
            "repositories_added": [{"id": id(&mut rng), "name": s[3]}],
            "repositories_removed": [],
        });
        let event = events[rng.random_range(0..events.len())];
        for h in f.host.parse_hint(&delivery(Some(event), body.clone())) {
            let text = serde_json::to_string(&h).unwrap();
            for v in &s {
                assert!(!text.contains(v.as_str()), "{event}: {text} carries {v}");
            }
        }
    }
}

// ---- the readers table (§14.2) ---------------------------------------------

fn account_names() -> BTreeMap<String, String> {
    stand()["accounts"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(n, id)| (id.to_string(), n.clone()))
        .collect()
}

/// Per repository, exactly which fixture accounts end up as readers
/// (`fixtures/github/expected.tsv`), for both credential kinds and both
/// deployments.
#[test]
fn readers_table_matches_expected_tsv() {
    let expected = parse_expected(include_str!("fixtures/github/expected.tsv")).unwrap();
    let names = account_names();
    for (kind, c) in [
        ("github", cfg()),
        (
            "github-server",
            GitHubConfig {
                deployment: Deployment::Server,
                ..cfg()
            },
        ),
    ] {
        for mode in [Mode::App, Mode::Pat] {
            let f = fx_with(mode, c.clone(), PKCS1);
            let bad = common::github_matrix_mismatches(&f.host, &f.id, &expected, kind, &names);
            assert!(bad.is_empty(), "{kind}:\n{}", bad.join("\n"));
            f.assert_clean();
        }
    }
    // The table bites: the outside collaborator listed on the internal
    // repository becomes a reader there, and is reported.
    let f = fx(Mode::Pat);
    f.edit_rows("pat", &collab("acme", "handbook", 1), |v| {
        v[0]["id"] = 15.into();
    });
    let bad = common::github_matrix_mismatches(&f.host, &f.id, &expected, "github", &names);
    assert!(
        bad.iter().any(|b| b.starts_with("handbook: readers")),
        "{bad:?}"
    );
}

// ---- R124 slice 2: account lookups (team-eval.md §1.3) ---------------------

use lanternfish_scm::lookup::{AccountAnswer, AccountKind, AccountQuery};

#[test]
fn github_lookup_by_id_and_by_login_in_both_modes() {
    for (mode, label) in [(Mode::App, "inst-acme"), (Mode::Pat, "pat")] {
        let f = fx(mode);
        let user =
            serde_json::json!({"login": "alice", "id": 11, "name": "Alice A", "type": "User"});
        f.t.get(label, "/user/11", json(200, user.clone()));
        f.t.get(label, "/users/Alice", json(200, user));
        f.t.get(
            label,
            "/user/99",
            json(404, serde_json::json!({"message": "Not Found"})),
        );
        f.t.get(
            label,
            "/user/12",
            json(200, serde_json::json!({"login": "carol", "id": 13})),
        );
        let q = |q| block_on(f.host.lookup_account(&f.id.id, &q));
        let want = AccountAnswer {
            id: "11".into(),
            login: Some("alice".into()),
            display: Some("Alice A".into()),
            kind: AccountKind::User,
        };
        assert_eq!(
            q(AccountQuery::Id("11".into())).unwrap(),
            Some(want.clone())
        );
        assert_eq!(q(AccountQuery::Login("Alice".into())).unwrap(), Some(want));
        assert_eq!(q(AccountQuery::Id("99".into())).unwrap(), None);
        assert!(
            q(AccountQuery::Id("12".into())).is_err(),
            "another id answered"
        );
        let n = f.t.log().len();
        assert!(q(AccountQuery::Login("a/../b".into())).is_err());
        assert_eq!(f.t.log().len(), n, "no request for a bad login");
        assert!(
            f.t.paths()
                .iter()
                .filter(|p| p.contains("/user"))
                .all(|p| p.starts_with(label)),
            "{label}: {:?}",
            f.t.paths()
        );
    }
}
