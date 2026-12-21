//! GitLab wiring of the daemon (design `docs/design/scm-gitlab.md` GL§14.3,
//! slice 12-gl-b): `kind = "gitlab"` config checks (GL§12.2), and the sync
//! role's inventory, post-inventory step and permission round against a
//! scripted, in-process GitLab (no network). What a principal may read is
//! checked with the rules `SyncedVisibility` applies ([`evaluate`] over the
//! store's facts). Fixture-verified only: the scripted host follows the
//! documented API, it is not a captured one.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lanternfish_daemon::config::Config;
use lanternfish_daemon::engine::inventory;
use lanternfish_daemon::gitlab::{self, LOSS_INVENTORY_STALE};
use lanternfish_daemon::identity::{self, NoResolver};
use lanternfish_daemon::sync::{self, HostSync};
use lanternfish_daemon::visibility::{Evaluated, SyncedConfig, evaluate};
use lanternfish_scm::error::HostError;
use lanternfish_scm::gitx::GitOptions;
use lanternfish_scm::host::BoxFut;
use lanternfish_scm::http::{Request, Response, Transport, TransportError};
use lanternfish_scm::model::{
    AclUnit, Grant, Granularity, HostAccount, HostId, HostRepoId, LossReason, PermSnapshot,
    PrincipalId, RepoKey, RepoMeta, SnapshotScope, Subject, UnixMillis, Visibility,
};
use lanternfish_scm::reconcile::PrSources;
use lanternfish_scm::store::{PermState, RepoState, Store};
use serde_json::{Value, json};

mod enrolled_link;
mod rename_stand;

const ORIGIN: &str = "https://gitlab.example.test";
const ADMIN: i64 = 50;
const HOST: &str = "gitlab";

// ---- the scripted GitLab ------------------------------------------------

#[derive(Debug, Clone)]
struct Proj {
    path: &'static str,
    visibility: &'static str,
    ral: &'static str,
    pending_deletion: bool,
    /// user id → access level.
    members: BTreeMap<i64, i64>,
    /// (iid, source branch, source project id).
    mrs: Vec<(i64, &'static str, i64)>,
}

#[derive(Debug, Clone)]
struct User {
    state: &'static str,
    external: bool,
    /// `locked` on `GET /users/:id` (an administrator's view only; the
    /// `members/all` row still says `state: active`).
    locked: bool,
    /// `is_admin` on `GET /users/:id`.
    admin: bool,
}

/// What a second store connection does when a Sudo listing for `account`
/// arrives (a narrowing that lands after `t_r`).
#[derive(Debug, Clone)]
struct NarrowOnSudo {
    account: i64,
    store: PathBuf,
    meta: RepoMeta,
}

#[derive(Debug, Clone)]
struct World {
    projects: BTreeMap<i64, Proj>,
    users: BTreeMap<i64, User>,
    inventory_fails: bool,
    reject_token: bool,
    token_checks: usize,
    replace_after_pat: Option<PathBuf>,
    inventories: usize,
    /// Accounts Sudo is refused for (403) while the self-Sudo works.
    sudo_refused: BTreeSet<i64>,
    /// Every Sudo is refused, the self-Sudo included.
    sudo_broken: bool,
    /// `GET /user` no longer says administrator.
    admin_demoted: bool,
    /// Projects whose `members/all` answers an empty list.
    members_hidden: BTreeSet<i64>,
    /// Status `merge_requests` answers with instead of 200.
    mr_status: Option<u16>,
    narrow: Option<NarrowOnSudo>,
    /// The token breaks (every Sudo refused, the self-Sudo included) at the
    /// first Sudo for this account: after the round's self-check passed.
    break_sudo_at: Option<i64>,
    /// Projects whose `members/all` answers 500.
    members_fail: BTreeSet<i64>,
    /// (account, project) pairs the Sudo project listing leaves out while
    /// `members/all` still lists the member: a listing narrower than
    /// `members/all` (the case `user_listing_denies = false` is for).
    sudo_omits: BTreeSet<(i64, i64)>,
    /// Accounts whose Sudo project listing was answered, in order.
    sudo_listed: Vec<i64>,
    /// Raise `stop` once this many Sudo project listings were answered
    /// (the daemon's stop flag, standing in for a spent budget).
    stop_after_listings: Option<usize>,
    stop: Arc<AtomicBool>,
    calls: usize,
}

fn uid(n: &str) -> i64 {
    match n {
        "alice" => 2,
        "bob" => 3,
        "carol" => 4,
        "dave" => 5,
        "erin" => 6,
        "xavier" => 8,
        _ => panic!("{n}"),
    }
}

fn world() -> World {
    let p = |path, visibility, members: &[(&str, i64)]| Proj {
        path,
        visibility,
        ral: "enabled",
        pending_deletion: false,
        members: members.iter().map(|(n, l)| (uid(n), *l)).collect(),
        mrs: vec![],
    };
    let mut projects = BTreeMap::from([
        (
            101,
            p("acme/core", "private", &[("alice", 30), ("bob", 20)]),
        ),
        (
            102,
            p("acme/handbook", "internal", &[("bob", 30), ("xavier", 20)]),
        ),
        (103, p("acme/oss", "public", &[])),
        (104, p("acme/secret", "private", &[("dave", 40)])),
        (105, p("acme/docs", "internal", &[])),
        (106, p("acme/vault", "private", &[("alice", 30)])),
        (107, p("acme/old", "private", &[("alice", 30)])),
    ]);
    projects.get_mut(&101).unwrap().mrs = vec![(1, "feature-x", 101), (2, "main", 999)];
    let users = ["alice", "bob", "carol", "dave", "erin", "xavier"]
        .into_iter()
        .map(|n| {
            (
                uid(n),
                User {
                    state: "active",
                    external: n == "xavier",
                    locked: false,
                    admin: false,
                },
            )
        })
        .collect();
    World {
        projects,
        users,
        inventory_fails: false,
        reject_token: false,
        token_checks: 0,
        replace_after_pat: None,
        inventories: 0,
        sudo_refused: BTreeSet::new(),
        sudo_broken: false,
        admin_demoted: false,
        members_hidden: BTreeSet::new(),
        mr_status: None,
        narrow: None,
        break_sudo_at: None,
        members_fail: BTreeSet::new(),
        sudo_omits: BTreeSet::new(),
        sudo_listed: Vec::new(),
        stop_after_listings: None,
        stop: Arc::new(AtomicBool::new(false)),
        calls: 0,
    }
}

fn reply(status: u16, v: Value) -> Response {
    Response {
        status,
        headers: vec![("content-type".into(), "application/json".into())],
        body: serde_json::to_vec(&v).unwrap(),
    }
}

fn project_json(id: i64, p: &Proj) -> Value {
    json!({
        "id": id,
        "path_with_namespace": p.path,
        "visibility": p.visibility,
        "repository_access_level": p.ral,
        "archived": false,
        "marked_for_deletion_on": if p.pending_deletion { json!("2026-12-30") } else { Value::Null },
        "default_branch": "main",
        "updated_at": "2026-12-01T00:00:00Z",
        // Never used by the adapter (S7).
        "http_url_to_repo": "https://evil.example.test/x.git",
    })
}

/// A GitLab answering from `World`, as the documented API does.
#[derive(Debug)]
struct Fake(Arc<Mutex<World>>);

impl Fake {
    fn answer(&self, req: &Request) -> Response {
        let mut w = self.0.lock().unwrap();
        w.calls += 1;
        let sudo: Option<i64> = req
            .headers
            .iter()
            .find(|(k, _)| k == "Sudo")
            .map(|(_, v)| v.expose().parse().unwrap());
        assert!(
            !req.path_and_query.contains("sudo="),
            "Sudo travels in the header only"
        );
        assert!(
            req.headers
                .iter()
                .any(|(k, v)| k == "PRIVATE-TOKEN" && v.expose() == "glpat-sync"),
            "every call carries the sync token"
        );
        let (path, query) = req
            .path_and_query
            .split_once('?')
            .unwrap_or((req.path_and_query.as_str(), ""));
        let q: BTreeMap<&str, &str> = query
            .split('&')
            .filter(|s| !s.is_empty())
            .map(|kv| kv.split_once('=').unwrap())
            .collect();
        let seg: Vec<&str> = path.trim_start_matches("/api/v4/").split('/').collect();
        let forbidden = || {
            reply(
                403,
                json!({"message": "403 Forbidden - Must be admin to use sudo"}),
            )
        };
        match (seg.as_slice(), sudo) {
            (["personal_access_tokens", "self"], None) => {
                w.token_checks += 1;
                if let Some(file) = w.replace_after_pat.take() {
                    std::fs::write(file, "glpat-replacement").unwrap();
                }
                reply(
                    200,
                    json!({"active": !w.reject_token, "revoked": w.reject_token,
                    "user_id": ADMIN, "scopes": ["read_api", "read_repository", "sudo"],
                    "expires_at": "2099-01-01"}),
                )
            }
            (["users", id, "memberships"], None) if *id == ADMIN.to_string() => {
                reply(200, json!([]))
            }
            (["version"], None) => reply(200, json!({"version": "19.6.2", "revision": "x"})),
            (["user"], s) => {
                if s.is_some() && s == w.break_sudo_at {
                    w.sudo_broken = true;
                }
                let me = json!({"id": ADMIN, "username": "lfsync", "state": "active",
                                "is_admin": !w.admin_demoted});
                match s {
                    None => reply(200, me),
                    Some(_) if w.sudo_broken => forbidden(),
                    Some(ADMIN) => reply(200, me),
                    Some(a) if w.sudo_refused.contains(&a) => forbidden(),
                    Some(a) => match w.users.get(&a) {
                        Some(u) => reply(200, json!({"id": a, "state": u.state})),
                        None => reply(
                            404,
                            json!({"message": format!("404 User with ID or username '{a}' Not Found")}),
                        ),
                    },
                }
            }
            (["users", id], None) if id.parse::<i64>().ok() == Some(ADMIN) => reply(
                200,
                json!({"id": ADMIN, "username": "lfsync", "state": "active",
                       "external": false, "is_admin": !w.admin_demoted, "locked": false}),
            ),
            (["users", id], None) => {
                let id: i64 = id.parse().unwrap();
                match w.users.get(&id) {
                    Some(u) => reply(
                        200,
                        json!({"id": id, "username": format!("u{id}"), "state": u.state,
                               "external": u.external, "is_admin": u.admin, "locked": u.locked}),
                    ),
                    None => reply(404, json!({"message": "404 User Not Found"})),
                }
            }
            (["projects"], s) => {
                let after: i64 = q.get("id_after").map_or(0, |v| v.parse().unwrap());
                let per: usize = q["per_page"].parse().unwrap();
                assert_eq!(q["pagination"], "keyset");
                match s {
                    None => {
                        w.inventories += 1;
                        if w.inventory_fails {
                            return reply(500, json!({"message": "500 Internal Server Error"}));
                        }
                        let rows: Vec<Value> = w
                            .projects
                            .iter()
                            .filter(|(id, _)| **id > after)
                            .take(per)
                            .map(|(id, p)| project_json(*id, p))
                            .collect();
                        reply(200, Value::Array(rows))
                    }
                    Some(a) => {
                        if let Some(n) = w.narrow.clone()
                            && n.account == a
                        {
                            w.narrow = None;
                            let mut st = Store::open(&n.store).unwrap();
                            st.upsert_repo(&n.meta, UnixMillis::now()).unwrap();
                        }
                        if w.sudo_broken || w.sudo_refused.contains(&a) {
                            return forbidden();
                        }
                        if after == 0 {
                            w.sudo_listed.push(a);
                            if w.stop_after_listings == Some(w.sudo_listed.len()) {
                                w.stop.store(true, Ordering::SeqCst);
                            }
                        }
                        let min: i64 = q["min_access_level"].parse().unwrap();
                        let rows: Vec<Value> = w
                            .projects
                            .iter()
                            .filter(|(id, p)| {
                                **id > after
                                    && p.members.get(&a).is_some_and(|l| *l >= min)
                                    && !w.sudo_omits.contains(&(a, **id))
                            })
                            .take(per)
                            .map(|(id, _)| json!({"id": id}))
                            .collect();
                        reply(200, Value::Array(rows))
                    }
                }
            }
            (["projects", id], None) => {
                let id: i64 = id.parse().unwrap();
                match w.projects.get(&id) {
                    Some(p) => reply(200, project_json(id, p)),
                    None => reply(404, json!({"message": "404 Project Not Found"})),
                }
            }
            (["projects", id, "members", "all"], None) => {
                let id: i64 = id.parse().unwrap();
                let Some(p) = w.projects.get(&id) else {
                    return reply(404, json!({"message": "404 Project Not Found"}));
                };
                if w.members_fail.contains(&id) {
                    return reply(500, json!({"message": "500 Internal Server Error"}));
                }
                if q["page"] != "1" || w.members_hidden.contains(&id) {
                    return reply(200, json!([]));
                }
                let rows: Vec<Value> = p
                    .members
                    .iter()
                    .map(|(u, l)| {
                        json!({"id": u, "username": format!("u{u}"),
                               "state": w.users.get(u).map_or("active", |x| x.state),
                               "access_level": l, "expires_at": null})
                    })
                    .collect();
                reply(200, Value::Array(rows))
            }
            (["projects", id, "merge_requests"], None) => {
                if let Some(s) = w.mr_status {
                    return reply(s, json!({"message": "x"}));
                }
                let id: i64 = id.parse().unwrap();
                if q["page"] != "1" {
                    return reply(200, json!([]));
                }
                let rows: Vec<Value> = w.projects[&id]
                    .mrs
                    .iter()
                    .map(|(iid, b, src)| {
                        json!({"iid": iid, "state": "opened", "source_branch": b,
                               "source_project_id": src, "target_project_id": id,
                               "updated_at": "2026-12-01T00:00:00Z"})
                    })
                    .collect();
                reply(200, Value::Array(rows))
            }
            other => panic!("unexpected request {other:?} {}", req.path_and_query),
        }
    }
}

impl Transport for Fake {
    fn origin(&self) -> &str {
        ORIGIN
    }
    fn send<'a>(&'a self, req: Request) -> BoxFut<'a, Result<Response, TransportError>> {
        let r = self.answer(&req);
        Box::pin(async move { Ok(r) })
    }
}

// ---- config ---------------------------------------------------------------

fn secret(dir: &Path, name: &str, body: &str) -> String {
    let p = dir.join(name);
    std::fs::write(&p, body).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    p.display().to_string()
}

fn config_text(dir: &Path) -> String {
    format!(
        r#"
data_dir = "{data}"
roles = ["sync"]

[serve]
listen = "127.0.0.1:0"

[auth]
mode = "static"
static_tokens = "{tokens}"

[[host]]
id = "gitlab"
kind = "gitlab"
base_url = "{ORIGIN}"

[host.sync_identity]
cred_kind = "pat"
secret = "file:{tok}"
scopes = ["read_api", "sudo", "read_repository"]

[host.gitlab]
user_listing_denies = true
members_per_minute = 200.0

[[principal]]
id = "alice"
links = {{ gitlab = {{ id = "2" }} }}

[[principal]]
id = "bob"
links = {{ gitlab = {{ id = "3" }} }}

[[principal]]
id = "carol"
links = {{ gitlab = {{ id = "4" }} }}

[[principal]]
id = "dave"
links = {{ gitlab = {{ id = "5" }} }}

[[principal]]
id = "erin"
links = {{ gitlab = {{ id = "6" }} }}

[[principal]]
id = "xavier"
links = {{ gitlab = {{ id = "8" }} }}

[[principal]]
id = "nolink"
"#,
        data = dir.join("data").display(),
        tokens = secret(dir, "tokens.json", "{\"tokens\":[]}"),
        tok = secret(dir, "gitlab.token", "glpat-sync\n"),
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

/// GL§12.1 accepted (through `Config::load`, what `check-config` runs);
/// every GL§12.2 case refused with a message that names it.
#[test]
fn gitlab_config_is_validated() {
    let dir = tempfile::tempdir().unwrap();
    let good = config_text(dir.path());
    let path = dir.path().join("lanternfish.toml");
    std::fs::write(&path, &good).unwrap();
    let c = Config::load(&path).unwrap();
    assert!(c.hosts[0].gitlab.as_ref().unwrap().user_listing_denies);
    // The table is optional: every key has a default.
    let bare = good.replace(
        "[host.gitlab]\nuser_listing_denies = true\nmembers_per_minute = 200.0\n",
        "",
    );
    assert!(check(&bare).unwrap().hosts[0].gitlab.is_none());
    let scopes = "scopes = [\"read_api\", \"sudo\", \"read_repository\"]";
    for (from, to, needle) in [
        (
            "cred_kind = \"pat\"",
            "cred_kind = \"pat\"\nexpires_at = \"2027-01-31\"",
            "expires_at is only read for kind = \"bbc\"",
        ),
        (
            "cred_kind = \"pat\"",
            "cred_kind = \"token\"",
            "cred_kind = \"pat\"",
        ),
        (
            "cred_kind = \"pat\"",
            "cred_kind = \"deploy_token\"",
            "deploy tokens cannot use",
        ),
        (
            scopes,
            "scopes = [\"read_api\", \"read_repository\"]",
            "\"sudo\"",
        ),
        (
            scopes,
            "scopes = [\"sudo\", \"read_repository\"]",
            "\"read_api\"",
        ),
        (
            scopes,
            "scopes = [\"read_api\", \"sudo\"]",
            "\"read_repository\"",
        ),
        (scopes, "scopes = [\"api\", \"sudo\"]", ""),
        (
            "base_url = \"https://gitlab.example.test\"",
            "base_url = \"https://gitlab.example.test/gitlab\"",
            "relative URL root",
        ),
        (
            "base_url = \"https://gitlab.example.test\"",
            "base_url = \"https://gitlab.example.test/\"",
            "bare https origin",
        ),
        (
            "base_url = \"https://gitlab.example.test\"",
            "base_url = \"http://gitlab.example.test\"",
            "https://",
        ),
        (
            "members_per_minute = 200.0",
            "members_per_minute = 0.0",
            "gitlab.members_per_minute must be",
        ),
        (
            "members_per_minute = 200.0",
            "members_per_minute = nan",
            "gitlab.members_per_minute must be",
        ),
        (
            "members_per_minute = 200.0",
            "api_per_hour = inf",
            "gitlab.api_per_hour must be",
        ),
        (
            "members_per_minute = 200.0",
            "page_size = 0",
            "page_size must be 1..=100",
        ),
        (
            "members_per_minute = 200.0",
            "page_size = 101",
            "page_size must be 1..=100",
        ),
        (
            "members_per_minute = 200.0",
            "sudo_scope = true",
            "unknown field",
        ),
        (
            "links = { gitlab = { id = \"2\" } }",
            "links = { gitlab = { id = \"02\" } }",
            "canonical GitLab user id",
        ),
        (
            "links = { gitlab = { id = \"2\" } }",
            "links = { gitlab = { id = \"-2\" } }",
            "canonical GitLab user id",
        ),
        (
            "links = { gitlab = { id = \"2\" } }",
            "links = { gitlab = \"alice\" }",
            "by username",
        ),
        (
            "base_url = \"https://gitlab.example.test\"\n",
            "base_url = \"https://gitlab.example.test\"\nanonymous_public = true\n",
            "anonymous_public is for gitea",
        ),
        (
            "base_url = \"https://gitlab.example.test\"\n",
            "base_url = \"https://gitlab.example.test\"\n[host.ado]\n",
            "[host.ado] is for",
        ),
        (
            "base_url = \"https://gitlab.example.test\"\n",
            "base_url = \"https://gitlab.example.test\"\n[host.bbc]\nworkspaces = [\"a\"]\n",
            "is for kind \"bbc\" only",
        ),
        (
            "base_url = \"https://gitlab.example.test\"\n",
            "base_url = \"https://gitlab.example.test\"\n[[host.repo]]\npath = \"x\"\nurl = \"https://x.example.test/x.git\"\n",
            "plain-git hosts only",
        ),
        (
            "base_url = \"https://gitlab.example.test\"\n",
            "base_url = \"https://gitlab.example.test\"\nwebhooks = true\n",
            "webhooks = true",
        ),
    ] {
        assert!(good.contains(from), "{from}");
        let text = good.replacen(from, to, 1);
        if needle.is_empty() {
            // `api` covers read_api and read_repository.
            check(&text).unwrap();
        } else {
            refused(&text, needle);
        }
    }
    // The broader api scope cannot enable a receiver that does not exist.
    let hooks = good
        .replacen(scopes, "scopes = [\"api\", \"sudo\"]", 1)
        .replacen(
            "base_url = \"https://gitlab.example.test\"\n",
            "base_url = \"https://gitlab.example.test\"\nwebhooks = true\n",
            1,
        );
    refused(&hooks, "webhooks = true");
    refused(
        &hooks.replace("roles = [\"sync\"]", "roles = [\"serve\"]"),
        "webhooks = true",
    );
    // `[host.gitlab]` is for gitlab hosts only.
    refused(
        &good.replacen("kind = \"gitlab\"", "kind = \"gitea\"", 1),
        "is for kind \"gitlab\" only",
    );
    // The sync role needs a credential; a serve-only process does not.
    let start = good.find("[host.sync_identity]").unwrap();
    let end = good.find("[host.gitlab]").unwrap();
    let mut without = good.clone();
    without.replace_range(start..end, "");
    refused(&without, "sync_identity is required for gitlab");
    check(&without.replacen("roles = [\"sync\"]", "roles = [\"serve\"]", 1)).unwrap();
}

/// `auth.oidc.link_claims` accepts a GitLab host (GL§7.9, §12.2), and an
/// IdP-asserted id must be canonical.
#[test]
fn gitlab_link_claims_are_accepted() {
    use lanternfish_daemon::config::canonical_account_id;
    use lanternfish_scm::caps::HostKind;
    let dir = tempfile::tempdir().unwrap();
    let text = format!(
        r#"
data_dir = "{data}"
roles = ["serve"]

[serve]
listen = "127.0.0.1:0"

[auth]
mode = "oidc"

[auth.oidc]
issuer = "https://idp.example.test"
audience = "lanternfish"
principal_prefix = "oidc:"

[auth.oidc.link_claims.gitlab]
claim = "gitlab_uid"

[[host]]
id = "gitlab"
kind = "gitlab"
base_url = "{ORIGIN}"
"#,
        data = dir.path().join("data").display()
    );
    check(&text).unwrap();
    assert!(canonical_account_id(HostKind::GitLab, "17"));
    assert!(!canonical_account_id(HostKind::GitLab, "017"));
    assert!(!canonical_account_id(HostKind::GitLab, "alice"));
}

// ---- the round --------------------------------------------------------------

struct Fx {
    dir: tempfile::TempDir,
    cfg: Config,
    world: Arc<Mutex<World>>,
    hs: HostSync,
    store: Store,
    unlisted: BTreeSet<RepoKey>,
}

fn host_sync(cfg: &Config, world: &Arc<Mutex<World>>, dir: &Path) -> HostSync {
    HostSync::gitlab(
        cfg,
        &cfg.hosts[0],
        Arc::new(Fake(world.clone())),
        GitOptions::new(dir.join("tmp")),
    )
    .unwrap()
}

fn fx() -> Fx {
    fx_config(|t| t)
}

/// [`fx`] over an edited config text.
fn fx_config(edit: impl FnOnce(String) -> String) -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let cfg = check(&edit(config_text(dir.path()))).unwrap();
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    let world = Arc::new(Mutex::new(world()));
    let hs = host_sync(&cfg, &world, dir.path());
    let mut store = Store::open(&cfg.store_path()).unwrap();
    identity::apply(&mut store, &cfg, &NoResolver, UnixMillis::now()).unwrap();
    Fx {
        dir,
        cfg,
        world,
        hs,
        store,
        unlisted: BTreeSet::new(),
    }
}

#[test]
fn gitlab_credential_rejection_prevents_inventory() {
    let f = fx();
    f.w().projects.clear();
    f.w().reject_token = true;
    let stop = f.w().stop.clone();
    sync::run_host_observed(
        &f.hs,
        &f.cfg.store_path(),
        &Default::default(),
        &stop,
        Duration::from_millis(1),
        Duration::from_secs(1),
        sync::RoundHooks {
            first_attempt: &|| stop.store(true, Ordering::SeqCst),
            after_inventory: &|_| panic!("rejected credential completed a round"),
        },
    )
    .unwrap();
    let w = f.w();
    assert_eq!(w.inventories, 0, "rejected credentials must gate inventory");
    assert_eq!(w.token_checks, 1);
    assert!(
        f.store
            .perm_freshness()
            .unwrap()
            .values()
            .all(|h| h.last_repo_sweep.is_none())
    );
}

#[test]
fn gitlab_credential_check_caches_only_success() {
    let f = fx();
    f.w().projects.clear();
    let stop = f.w().stop.clone();
    let rounds = std::cell::Cell::new(0);
    sync::run_host(
        &f.hs,
        &f.cfg.store_path(),
        &Default::default(),
        &stop,
        Duration::from_millis(1),
        Duration::from_millis(1),
        &|_| {
            rounds.set(rounds.get() + 1);
            stop.store(rounds.get() == 2, Ordering::SeqCst);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(rounds.get(), 2);
    assert_eq!(f.w().token_checks, 1);
}

#[test]
fn gitlab_credential_failure_releases_cold_index_without_reporting_startup() {
    let f = fx();
    f.w().reject_token = true;
    f.w().projects.clear();
    let attempts = std::cell::Cell::new(0);
    let rounds = std::cell::Cell::new(0);
    let stop = f.w().stop.clone();
    let run = || {
        sync::run_host_observed(
            &f.hs,
            &f.cfg.store_path(),
            &Default::default(),
            &stop,
            Duration::from_millis(1),
            Duration::from_secs(1),
            sync::RoundHooks {
                first_attempt: &|| {
                    attempts.set(attempts.get() + 1);
                    if f.w().reject_token {
                        stop.store(true, Ordering::SeqCst);
                    }
                },
                after_inventory: &|_| {
                    rounds.set(rounds.get() + 1);
                    stop.store(true, Ordering::SeqCst);
                    Ok(())
                },
            },
        )
        .unwrap()
    };
    run();
    assert_eq!((attempts.get(), rounds.get()), (1, 0));
    assert_eq!(f.w().inventories, 0);
    // Retry with the same adapter, without waiting for the production backoff.
    f.w().reject_token = false;
    stop.store(false, Ordering::SeqCst);
    run();
    assert_eq!(f.w().token_checks, 2);
    assert_eq!((attempts.get(), rounds.get()), (2, 1));
}

#[test]
fn gitlab_credential_cannot_change_during_validation() {
    let f = fx();
    f.w().replace_after_pat = Some(f.dir.path().join("gitlab.token"));
    let sync::Adapter::GitLab(s) = &f.hs.adapter else {
        unreachable!()
    };
    let r = lanternfish_daemon::engine::block_on(
        s.host
            .validate_sync_credential(&f.hs.identity.id, &mut || Ok(())),
    );
    assert!(r.is_err() || !r.unwrap().accepted);
}

#[test]
fn gitlab_credential_charges_each_probe_before_sending() {
    let f = fx();
    let sync::Adapter::GitLab(s) = &f.hs.adapter else {
        unreachable!()
    };
    let mut charges = 0;
    let r = lanternfish_daemon::engine::block_on(s.host.validate_sync_credential(
        &f.hs.identity.id,
        &mut || {
            charges += 1;
            if charges == 3 {
                return Err(HostError::Transient {
                    detail: "budget denied".into(),
                });
            }
            Ok(())
        },
    ));
    assert!(r.is_err());
    assert_eq!(charges, 3);
    assert_eq!(f.w().calls, 2);
    assert_eq!(f.w().token_checks, 0);
}

#[test]
fn gitlab_credential_rejections_identify_the_required_action() {
    let f = fx();
    let sync::Adapter::GitLab(s) = &f.hs.adapter else {
        unreachable!()
    };
    f.w().reject_token = true;
    f.w().sudo_broken = true;
    let report = lanternfish_daemon::engine::block_on(
        s.host
            .validate_sync_credential(&f.hs.identity.id, &mut || Ok(())),
    )
    .unwrap();
    assert!(!report.accepted);
    assert_eq!(
        report.rejections,
        [
            "token is not active",
            "self-sudo refused: check the administrator and sudo scope"
        ]
    );
}

#[test]
fn gitlab_credential_rechecks_source_permissions_and_value_after_validation() {
    let f = fx();
    let sync::Adapter::GitLab(s) = &f.hs.adapter else {
        unreachable!()
    };
    let report = lanternfish_daemon::engine::block_on(
        s.host
            .validate_sync_credential(&f.hs.identity.id, &mut || Ok(())),
    )
    .unwrap();
    assert!(report.accepted);
    let file = f.dir.path().join("gitlab.token");
    let sent = f.w().calls;
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(lanternfish_daemon::engine::block_on(s.host.self_check(&f.hs.identity.id)).is_err());
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(&file, "glpat-replacement").unwrap();
    assert!(lanternfish_daemon::engine::block_on(s.host.self_check(&f.hs.identity.id)).is_err());
    assert_eq!(f.w().calls, sent);
}

#[test]
fn gitlab_credential_completes_one_probe_per_hour_without_restarting() {
    let f = fx_config(|t| {
        t.replace(
            "members_per_minute = 200.0",
            "members_per_minute = 200.0\napi_per_hour = 1.0",
        )
    });
    let stop = AtomicBool::new(false);
    let mut budget = f.hs.budget().unwrap();
    let start = UnixMillis::now();
    let clock = std::cell::Cell::new(start);
    let mut last_calls = 0;
    let mut sent_at = Vec::new();
    let ready = gitlab::credential_ready(
        &f.hs,
        || clock.get(),
        &mut budget,
        &stop,
        &mut |_, delay| {
            assert!(
                delay <= sync::HEARTBEAT_EVERY,
                "the host loop must be serviced while waiting"
            );
            let calls = f.w().calls;
            if calls != last_calls {
                assert_eq!(calls, last_calls + 1);
                sent_at.push(clock.get().0 - start.0);
                last_calls = calls;
            }
            clock.set(UnixMillis(clock.get().0 + delay.as_millis() as i64));
            true
        },
    );
    assert!(ready, "validation must finish across hourly quota windows");
    sent_at.push(clock.get().0 - start.0);
    assert_eq!(sent_at, [0, 3_600_000, 7_200_000, 10_800_000, 14_400_000]);
    assert_eq!(f.w().calls, 5);
    assert_eq!(f.w().token_checks, 1);
}

#[test]
fn gitlab_credential_quota_wait_releases_cold_gate_and_obeys_shutdown() {
    let f = fx_config(|t| {
        t.replace(
            "members_per_minute = 200.0",
            "members_per_minute = 200.0\napi_per_hour = 1.0",
        )
    });
    let stop = AtomicBool::new(false);
    sync::run_host_observed(
        &f.hs,
        &f.cfg.store_path(),
        &Default::default(),
        &stop,
        Duration::from_millis(1),
        Duration::from_secs(1),
        sync::RoundHooks {
            first_attempt: &|| stop.store(true, Ordering::SeqCst),
            after_inventory: &|_| {
                panic!("a host waiting for its next validation probe cannot complete startup")
            },
        },
    )
    .unwrap();
    assert_eq!(f.w().calls, 1);
    assert_eq!(f.w().inventories, 0);
    assert!(
        f.store.perm_freshness().unwrap()[f.hs.id()]
            .last_repo_sweep
            .is_none()
    );
}

fn key(id: i64) -> RepoKey {
    RepoKey::new(
        HostId::new(HOST).unwrap(),
        HostRepoId::new(id.to_string()).unwrap(),
    )
}

fn name(k: &RepoKey) -> String {
    let id: i64 = k.repo.as_str().parse().unwrap();
    world().projects[&id]
        .path
        .trim_start_matches("acme/")
        .into()
}

/// Every project of the world, as a successful listing returns them.
fn all_keys() -> Vec<RepoKey> {
    world().projects.keys().map(|id| key(*id)).collect()
}

fn user_scope(account: i64) -> SnapshotScope {
    SnapshotScope::User {
        account: HostAccount {
            host: HostId::new(HOST).unwrap(),
            account: account.to_string(),
        },
    }
}

impl Fx {
    fn w(&self) -> std::sync::MutexGuard<'_, World> {
        self.world.lock().unwrap()
    }

    /// What `run_host` does after a listing: inventory, revive, the GitLab
    /// post-inventory step. `true` when the listing succeeded.
    fn list(&mut self) -> bool {
        let now = UnixMillis::now();
        let keys = inventory(&mut self.store, &self.hs, now, &mut self.unlisted).unwrap();
        if let Some(k) = &keys {
            sync::revive(&mut self.store, k, now).unwrap();
        }
        gitlab::after_inventory(&mut self.store, &self.hs, now, keys.as_deref()).unwrap();
        keys.is_some()
    }

    fn round(&mut self, repo_due: bool, user_due: bool) {
        let mut budget = self.hs.budget().unwrap();
        lanternfish_daemon::engine::perm_round(
            &mut self.store,
            &self.hs,
            repo_due,
            user_due,
            &mut budget,
            &AtomicBool::new(false),
        )
        .unwrap();
    }

    /// A round run with the world's stop flag (cleared first).
    fn round_stoppable(&mut self, repo_due: bool, user_due: bool) {
        let stop = self.w().stop.clone();
        stop.store(false, Ordering::SeqCst);
        let mut budget = self.hs.budget().unwrap();
        lanternfish_daemon::engine::perm_round(
            &mut self.store,
            &self.hs,
            repo_due,
            user_due,
            &mut budget,
            &stop,
        )
        .unwrap();
    }

    fn setup(&mut self) {
        assert!(self.list());
        self.round(true, true);
    }

    fn eval_at(&self, p: &str, now: UnixMillis) -> Evaluated {
        let facts = self.store.perm_facts(&PrincipalId(p.into())).unwrap();
        let cfg = SyncedConfig {
            max_staleness: Duration::from_secs(86_400),
            host_max_staleness: Default::default(),
            public_visible_to_all: false,
            cache_ttl: Duration::from_secs(1),
            mirrors_root: self.dir.path().join("mirrors"),
        };
        evaluate(&facts, now, &cfg)
    }

    fn readable_at(&self, p: &str, now: UnixMillis) -> Vec<String> {
        let mut out: Vec<String> = self
            .eval_at(p, now)
            .units
            .keys()
            .map(|u| name(u.repo()))
            .collect();
        out.sort();
        out.dedup();
        out
    }

    fn readable(&self, p: &str) -> Vec<String> {
        self.readable_at(p, UnixMillis::now())
    }

    fn state(&self, id: i64) -> (RepoState, PermState) {
        let r = self.store.repo(&key(id)).unwrap().unwrap();
        (r.state, r.perm_state)
    }

    fn user_snap(&self, account: i64) -> lanternfish_scm::store::StoredSnapshot {
        self.store
            .current_snapshot(&user_scope(account))
            .unwrap()
            .unwrap()
    }

    fn restart(&self) -> HostSync {
        host_sync(&self.cfg, &self.world, self.dir.path())
    }
}

const ALL: [&str; 7] = ["alice", "bob", "carol", "dave", "erin", "xavier", "nolink"];

/// Pending → granted after the first round, nothing before it; internal
/// projects reach non-external accounts through their user round only,
/// never an external or an unlinked principal.
#[test]
fn pending_then_granted_and_internal_path() {
    let mut f = fx();
    assert!(f.list());
    for id in 101..=107 {
        assert_eq!(f.state(id), (RepoState::Active, PermState::Pending), "{id}");
    }
    for p in ALL {
        assert!(f.readable(p).is_empty(), "{p}");
    }
    // Repo sweep only: members and public; internal reaches members only.
    f.round(true, false);
    assert_eq!(f.readable("alice"), ["core", "old", "oss", "vault"]);
    assert_eq!(f.readable("bob"), ["core", "handbook", "oss"]);
    assert_eq!(f.readable("carol"), ["oss"]);
    assert_eq!(f.readable("xavier"), ["handbook", "oss"]);
    // User round: the internal path for active, non-external accounts.
    f.round(false, true);
    assert_eq!(
        f.readable("alice"),
        ["core", "docs", "handbook", "old", "oss", "vault"]
    );
    assert_eq!(f.readable("carol"), ["docs", "handbook", "oss"]);
    assert_eq!(f.readable("dave"), ["docs", "handbook", "oss", "secret"]);
    assert_eq!(f.readable("xavier"), ["handbook", "oss"]);
    assert!(f.readable("nolink").is_empty());
    // Every user snapshot is complete.
    for a in [2, 3, 4, 5, 6, 8] {
        assert!(f.user_snap(a).complete, "{a}");
    }
}

/// A blocked account loses everything but public projects at its next user
/// round (no sweep), and gets it back once unblocked.
#[test]
fn block_takes_effect_at_the_next_user_round() {
    let mut f = fx();
    f.setup();
    f.w().users.get_mut(&2).unwrap().state = "blocked";
    f.round(false, true);
    assert_eq!(f.readable("alice"), ["oss"]);
    let s = f.user_snap(2);
    assert!(s.complete && s.grants.is_empty());
    f.w().users.get_mut(&2).unwrap().state = "active";
    f.round(false, true);
    assert_eq!(
        f.readable("alice"),
        ["core", "docs", "handbook", "old", "oss", "vault"]
    );
}

/// A membership removal is suspended by deny evidence before any sweep,
/// survives the next sweep, and is lifted when the membership returns.
#[test]
fn removal_is_suspended_before_the_sweep_and_restored() {
    let mut f = fx();
    f.setup();
    f.w().projects.get_mut(&101).unwrap().members.remove(&3);
    f.round(false, true);
    assert_eq!(f.readable("bob"), ["docs", "handbook", "oss"]);
    let core = AclUnit::Repo { repo: key(101) };
    assert_eq!(
        f.store.suspensions(&core).unwrap(),
        vec![("account".to_string(), "3".to_string())]
    );
    f.w().projects.get_mut(&101).unwrap().members.insert(3, 20);
    f.round(false, true);
    assert_eq!(f.readable("bob"), ["core", "docs", "handbook", "oss"]);
    assert!(f.store.suspensions(&core).unwrap().is_empty());
}

/// Removal of a non-external member from an internal project: still
/// visible through the internal path (no deny evidence on it); of an
/// external member: suspended.
#[test]
fn internal_removal_keeps_the_internal_path() {
    let mut f = fx();
    f.setup();
    {
        let mut w = f.w();
        let h = w.projects.get_mut(&102).unwrap();
        h.members.remove(&3);
        h.members.remove(&8);
    }
    f.round(false, true);
    assert!(f.readable("bob").contains(&"handbook".to_string()));
    assert_eq!(f.readable("xavier"), ["oss"]);
    let handbook = AclUnit::Repo { repo: key(102) };
    assert_eq!(
        f.store.suspensions(&handbook).unwrap(),
        vec![("account".to_string(), "8".to_string())]
    );
}

/// With `user_listing_denies = false`, an account the host reports
/// blocked, deactivated, locked or deleted still loses its repo-scope
/// grants at its next user round, without waiting for a repo sweep: the
/// state `GET /users/:id` reports is an authoritative fact, not listing
/// evidence, so the flag does not apply to it. The account gets everything
/// back once it is active again. A membership removal of an active account
/// is listing evidence and stays off. Follow-up of review finding 5 (before
/// the fix the account kept its private repos until each one's next sweep;
/// a locked account, whose `members/all` row still says `active`, for
/// good).
#[test]
fn account_state_revokes_with_user_listing_denies_off() {
    let off = |t: String| {
        assert!(t.contains("user_listing_denies = true"));
        t.replacen(
            "user_listing_denies = true",
            "user_listing_denies = false",
            1,
        )
    };
    let everything = ["core", "docs", "handbook", "old", "oss", "vault"];
    for change in ["blocked", "deactivated", "locked", "deleted"] {
        let mut f = fx_config(off);
        f.setup();
        assert_eq!(f.readable("alice"), everything, "{change}");
        {
            let mut w = f.w();
            match change {
                "locked" => w.users.get_mut(&2).unwrap().locked = true,
                "deleted" => drop(w.users.remove(&2)),
                s => w.users.get_mut(&2).unwrap().state = s,
            }
        }
        f.round(false, true);
        assert_eq!(f.readable("alice"), ["oss"], "{change}");
        let s = f.user_snap(2);
        assert!(s.complete && s.grants.is_empty(), "{change}");
        // Still revoked after a sweep that re-grants the member rows (a
        // locked account's row says `active`; the fake keeps rows of a
        // deleted account too).
        f.round(true, true);
        assert_eq!(f.readable("alice"), ["oss"], "{change}");
        f.w().users.insert(
            2,
            User {
                state: "active",
                external: false,
                locked: false,
                admin: false,
            },
        );
        f.round(false, true);
        assert_eq!(f.readable("alice"), everything, "{change}");
    }
    // Listing evidence is still off: a removal waits for the sweep.
    let mut f = fx_config(off);
    f.setup();
    f.w().projects.get_mut(&101).unwrap().members.remove(&3);
    f.round(false, true);
    assert_eq!(f.readable("bob"), ["core", "docs", "handbook", "oss"]);
    let core = AclUnit::Repo { repo: key(101) };
    assert!(f.store.suspensions(&core).unwrap().is_empty());
    f.round(true, false);
    assert_eq!(f.readable("bob"), ["docs", "handbook", "oss"]);
}

/// Follow-up review finding (MEDIUM): with `user_listing_denies` off, an
/// administrator's user snapshot is never complete (`admin_not_expanded`).
/// A lock suspends its member grants (account state is evidence whatever
/// the flag says); once the account is active again, its next user round
/// lifts them although that snapshot is incomplete, because with the flag
/// off the listing is no evidence to keep them. Before the fix the
/// incomplete snapshot re-dated the suspensions past itself every round,
/// so the admin stayed cut off from repos members/all still granted it.
#[test]
fn reactivated_admin_regains_member_grants_with_user_listing_denies_off() {
    let off = |t: String| {
        t.replacen(
            "user_listing_denies = true",
            "user_listing_denies = false",
            1,
        )
    };
    let everything = ["core", "docs", "handbook", "old", "oss", "vault"];
    let mut f = fx_config(off);
    {
        let mut w = f.w();
        w.users.get_mut(&2).unwrap().admin = true;
        // Her Sudo listing leaves out vault; members/all grants it.
        w.sudo_omits.insert((2, 106));
    }
    f.setup();
    assert_eq!(f.readable("alice"), everything);
    let s = f.user_snap(2);
    assert!(!s.complete, "an admin's listing is lossy");
    assert!(
        !s.grants
            .iter()
            .any(|g| g.unit == AclUnit::Repo { repo: key(106) })
    );
    f.w().users.get_mut(&2).unwrap().locked = true;
    f.round(false, true);
    assert_eq!(f.readable("alice"), ["oss"]);
    assert!(f.user_snap(2).complete);
    f.w().users.get_mut(&2).unwrap().locked = false;
    f.round(false, true);
    assert!(!f.user_snap(2).complete);
    assert_eq!(f.readable("alice"), everything, "lifted on reactivation");
    let vault = AclUnit::Repo { repo: key(106) };
    assert!(f.store.suspensions(&vault).unwrap().is_empty());
    // And it stays lifted across a sweep and another user round.
    f.round(true, true);
    assert_eq!(f.readable("alice"), everything);
}

/// An internal project made public (follow-up of review finding 6). The
/// listing stores it `public`: a widening, so no reset, permissions stay
/// `ok` and nothing targets it. Until its next repo snapshot carries
/// `Anonymous`, the accounts that read it through the internal path keep
/// it, and nobody else gains it (the external account waits for the
/// sweep). Before the fix the next user round dropped it for every
/// internal-path reader, silently, until that sweep.
#[test]
fn internal_made_public_keeps_the_internal_path_until_its_sweep() {
    let mut f = fx();
    f.setup();
    assert_eq!(f.readable("carol"), ["docs", "handbook", "oss"]);
    assert_eq!(f.readable("xavier"), ["handbook", "oss"]);
    f.w().projects.get_mut(&105).unwrap().visibility = "public";
    assert!(f.list());
    let docs = f.store.repo(&key(105)).unwrap().unwrap();
    assert_eq!(docs.visibility, Visibility::Public);
    assert_eq!(f.state(105), (RepoState::Active, PermState::Ok));
    f.round(false, true);
    assert_eq!(f.readable("carol"), ["docs", "handbook", "oss"]);
    assert_eq!(
        f.readable("alice"),
        ["core", "docs", "handbook", "old", "oss", "vault"]
    );
    assert_eq!(f.readable("xavier"), ["handbook", "oss"]);
    assert!(f.user_snap(4).complete);
    // The sweep re-reads it: `Anonymous`, no internal subject, and it
    // leaves the internal path.
    f.round(true, true);
    let c = f
        .store
        .current_snapshot(&SnapshotScope::Repo { repo: key(105) })
        .unwrap()
        .unwrap();
    assert!(c.grants.iter().any(|g| g.subject == Subject::Anonymous));
    assert!(
        !c.grants
            .iter()
            .any(|g| g.subject == Subject::NonExternalAuthenticated)
    );
    assert_eq!(f.readable("carol"), ["docs", "handbook", "oss"]);
    assert_eq!(f.readable("xavier"), ["docs", "handbook", "oss"]);
    let derived = f
        .user_snap(4)
        .grants
        .iter()
        .any(|g| g.unit == AclUnit::Repo { repo: key(105) });
    assert!(!derived, "no derived grant once the snapshot says public");
}

/// A private project whose repository feature is disabled is invisible
/// after one listing, leaves no grant path (so no "pending" disclosure) to
/// its former readers, and comes back after its targeted sync once
/// re-enabled. Decides GL§20's open item: the leftover repo-scope grants
/// are cleared by an empty snapshot before the repo goes `unsynced`.
#[test]
fn disabled_private_repository_is_closed_in_one_round() {
    let mut f = fx();
    f.setup();
    assert!(f.readable("alice").contains(&"vault".to_string()));
    f.w().projects.get_mut(&106).unwrap().ral = "disabled";
    assert!(f.list());
    assert_eq!(f.state(106), (RepoState::Unsynced, PermState::Pending));
    assert!(!f.readable("alice").contains(&"vault".to_string()));
    let e = f.eval_at("alice", UnixMillis::now());
    assert!(e.pending_hosts.is_empty(), "{e:?}");
    let s = f
        .store
        .current_snapshot(&SnapshotScope::Repo { repo: key(106) })
        .unwrap()
        .unwrap();
    assert!(s.grants.is_empty() && s.complete);
    // A sweep and a user round do not bring it back (the sweep does not
    // ask for it, the user listing skips it).
    let calls = f.w().calls;
    f.round(true, true);
    assert!(!f.readable("alice").contains(&"vault".to_string()));
    assert_eq!(f.state(106).0, RepoState::Unsynced);
    assert!(
        f.eval_at("alice", UnixMillis::now())
            .pending_hosts
            .is_empty()
    );
    assert!(f.w().calls > calls);
    // A second listing changes nothing more.
    assert!(f.list());
    assert_eq!(f.state(106), (RepoState::Unsynced, PermState::Pending));
    // Re-enabled: listed, still pending; the round's targeted sync brings
    // it back with its current members.
    f.w().projects.get_mut(&106).unwrap().ral = "enabled";
    assert!(f.list());
    assert!(!f.readable("alice").contains(&"vault".to_string()));
    f.round(false, false);
    assert_eq!(f.state(106), (RepoState::Active, PermState::Ok));
    assert!(f.readable("alice").contains(&"vault".to_string()));
}

/// The repository feature disabled while every inventory listing fails:
/// the sweep's own read of the project closes it in the same round (it
/// does not wait for a listing), the user round then drops it from the
/// members' listings, and it stays closed until a listing shows it
/// enabled again. Review of 12-gl-c: before, the repo stayed `active`
/// with a member grant re-dated every user round.
#[test]
fn disabled_while_listings_fail_is_closed_by_the_sweep() {
    let mut f = fx();
    f.setup();
    assert!(f.readable("alice").contains(&"vault".to_string()));
    f.w().inventory_fails = true;
    f.w().projects.get_mut(&106).unwrap().ral = "disabled";
    assert!(!f.list());
    f.round(true, true);
    assert_eq!(f.state(106), (RepoState::Unsynced, PermState::Pending));
    assert!(f.store.repo(&key(106)).unwrap().unwrap().disabled);
    assert!(!f.readable("alice").contains(&"vault".to_string()));
    assert!(
        f.eval_at("alice", UnixMillis::now())
            .pending_hosts
            .is_empty()
    );
    let s = f
        .store
        .current_snapshot(&SnapshotScope::Repo { repo: key(106) })
        .unwrap()
        .unwrap();
    assert!(s.grants.is_empty() && s.complete);
    assert!(
        !f.user_snap(2)
            .grants
            .iter()
            .any(|g| g.unit == AclUnit::Repo { repo: key(106) })
    );
    // More rounds with listings still failing keep it closed.
    f.round(true, true);
    f.round(false, true);
    assert_eq!(f.state(106).0, RepoState::Unsynced);
    assert!(!f.readable("alice").contains(&"vault".to_string()));
    // Re-enabled and listed again: back after its targeted sync.
    f.w().projects.get_mut(&106).unwrap().ral = "enabled";
    f.w().inventory_fails = false;
    assert!(f.list());
    f.round(false, false);
    assert_eq!(f.state(106), (RepoState::Active, PermState::Ok));
    assert!(f.readable("alice").contains(&"vault".to_string()));
}

/// A project path GitLab accepts but that starts with `.` or holds `..`
/// (`alice/.dotfiles`, `acme/x..y`) is listed like any other; before the
/// review of 12-gl-c it failed every listing of the host.
#[test]
fn dot_paths_are_listed() {
    let mut f = fx();
    for (id, path) in [(108, "acme/.dotfiles"), (109, "acme/x..y")] {
        f.w().projects.insert(
            id,
            Proj {
                path,
                visibility: "private",
                ral: "enabled",
                pending_deletion: false,
                members: BTreeMap::from([(2, 30)]),
                mrs: vec![],
            },
        );
    }
    assert!(f.list());
    assert!(f.store.repo(&key(101)).unwrap().is_some());
    for (id, path) in [(108, "acme/.dotfiles"), (109, "acme/x..y")] {
        let r = f.store.repo(&key(id)).unwrap().unwrap();
        assert_eq!(r.repo_id, format!("{HOST}/{path}"));
        assert_eq!(r.clone_url, format!("{ORIGIN}/{path}.git"));
    }
    f.round(true, false);
    assert_eq!(f.state(108), (RepoState::Active, PermState::Ok));
    assert_eq!(f.state(109), (RepoState::Active, PermState::Ok));
}

/// A user round cut short (here by the stop flag, as by a spent budget)
/// resumes at the next round with the accounts it did not reach, so every
/// linked account is synced within a few rounds. Review of 12-gl-c: the
/// round walked accounts in the same order every time, so the tail was
/// never reached.
#[test]
fn a_cut_short_user_round_resumes_where_it_stopped() {
    let mut f = fx();
    f.setup();
    let all: BTreeSet<i64> = [2, 3, 4, 5, 6, 8].into();
    let mut seen = BTreeSet::new();
    for _ in 0..3 {
        std::thread::sleep(Duration::from_millis(5));
        let before: BTreeMap<i64, i64> =
            all.iter().map(|a| (*a, f.user_snap(*a).as_of.0)).collect();
        {
            let mut w = f.w();
            w.sudo_listed.clear();
            // Two listings per account on 19.6 (at T and at Guest, F7):
            // two accounts.
            w.stop_after_listings = Some(4);
        }
        f.round_stoppable(false, true);
        let mut listed = f.w().sudo_listed.clone();
        assert_eq!(listed.len(), 4, "{listed:?}");
        listed.dedup();
        assert_eq!(listed.len(), 2, "{listed:?}");
        for a in &listed {
            assert!(seen.insert(*a), "{a} synced again before the others");
            assert!(f.user_snap(*a).as_of.0 > before[a], "{a}");
        }
    }
    assert_eq!(seen, all);
}

/// The same with the repo still `active`: a disabled public project also
/// loses its `Anonymous` grant at once (effective visibility), and an
/// internal one its derived grants.
#[test]
fn disabled_public_and_internal_repositories_are_closed() {
    let mut f = fx();
    f.setup();
    f.w().projects.get_mut(&103).unwrap().ral = "disabled";
    f.w().projects.get_mut(&105).unwrap().ral = "disabled";
    assert!(f.list());
    for p in ALL {
        let r = f.readable(p);
        assert!(!r.contains(&"oss".to_string()), "{p}");
        assert!(!r.contains(&"docs".to_string()), "{p}");
    }
    f.round(true, true);
    assert!(!f.readable("carol").contains(&"docs".to_string()));
    assert!(!f.readable("carol").contains(&"oss".to_string()));
}

/// Inventory failing (here: after a restart, so no listing in this
/// process) while user rounds run: no derived internal grants, user
/// snapshots incomplete, and no deny evidence that would suspend an
/// internal project the account still reads. A fresh listing brings the
/// derived grants back.
/// `docs` made private, so `handbook` is the only internal project: the
/// stale rounds below then stay under the fleet guard's mass-deny
/// threshold and commit (with more derived grants lost at once the guard
/// holds the round as suspect instead: fail closed either way).
fn only_handbook_internal(f: &mut Fx) {
    f.w().projects.get_mut(&105).unwrap().visibility = "private";
    assert!(f.list());
    f.round(true, true);
    assert_eq!(f.readable("carol"), ["handbook", "oss"]);
}

#[test]
fn stale_inventory_derives_nothing_and_suspends_nothing() {
    let mut f = fx();
    f.setup();
    only_handbook_internal(&mut f);
    f.w().inventory_fails = true;
    f.hs = f.restart();
    assert!(!f.list());
    // bob no longer a member of handbook on the host: with the internal
    // path unknown, his listing must not be deny evidence.
    f.w().projects.get_mut(&102).unwrap().members.remove(&3);
    f.round(false, true);
    assert_eq!(f.readable("alice"), ["core", "old", "oss", "vault"]);
    assert_eq!(f.readable("carol"), ["oss"]);
    // bob still reads handbook through the member grant of its repo
    // snapshot: his listing omits it, but an incomplete listing is no
    // evidence (with the internal path unknown it may be how he reads it).
    assert!(f.readable("bob").contains(&"handbook".to_string()));
    let handbook = AclUnit::Repo { repo: key(102) };
    assert!(f.store.suspensions(&handbook).unwrap().is_empty());
    let s = f.user_snap(2);
    assert!(!s.complete);
    assert!(
        s.lossy
            .contains(&LossReason::Other(LOSS_INVENTORY_STALE.into()))
    );
    // External accounts derive nothing either way: complete.
    assert!(f.user_snap(8).complete);
    // The host answers again.
    f.w().inventory_fails = false;
    assert!(f.list());
    f.round(false, true);
    assert_eq!(
        f.readable("alice"),
        ["core", "handbook", "old", "oss", "vault"]
    );
    assert!(f.readable("bob").contains(&"handbook".to_string()));
    assert!(f.user_snap(2).complete);
}

/// Review M-C (perm-freshness): a derived internal-path grant counts as of
/// the evidence that the project is internal (the newer of the listing
/// that stored its visibility and the repo snapshot granting the internal
/// subject), never as of the later user round that expanded it. Both are
/// 1,700 s old here (inside the two-interval freshness bound): the grant
/// is served until that evidence is `max_staleness` old, and refused after,
/// though the user round itself is younger.
#[test]
fn a_derived_internal_grant_is_dated_by_its_evidence() {
    let mut f = fx();
    assert!(f.list());
    let old = UnixMillis(UnixMillis::now().0 - 1_700_000);
    gitlab::after_inventory(&mut f.store, &f.hs, old, Some(&all_keys())).unwrap();
    let k = key(105);
    let a = lanternfish_scm::guard::assess(
        &lanternfish_scm::guard::GuardConfig::default(),
        &lanternfish_scm::guard::SweepObservation {
            covered: 1,
            ..Default::default()
        },
    );
    f.store
        .commit_perm_snapshot(
            &PermSnapshot {
                scope: SnapshotScope::Repo { repo: k.clone() },
                as_of: old,
                granularity: Granularity::Repo,
                grants: vec![Grant {
                    subject: Subject::NonExternalAuthenticated,
                    unit: AclUnit::Repo { repo: k.clone() },
                    level: None,
                    evidence_as_of: None,
                }],
                visibility: Some(Visibility::Internal),
                complete: true,
                lossy: Vec::new(),
                identity: f.hs.identity.id.clone(),
            },
            &a,
            None,
            UnixMillis::now(),
        )
        .unwrap();
    // The round also syncs the pending repos (handbook, oss) now.
    f.round(false, true);
    let docs = "docs".to_string();
    assert!(f.readable("carol").contains(&docs));
    let day = 86_400_000;
    assert!(
        f.readable_at("carol", UnixMillis(old.0 + day - 60_000))
            .contains(&docs),
        "inside the bound"
    );
    assert!(
        !f.readable_at("carol", UnixMillis(old.0 + day + 60_000))
            .contains(&docs),
        "a derived grant outlived its evidence by the user round's age"
    );
}

/// Review M-C: a project the latest successful listing omitted (it stays
/// active for one more listing before it counts as gone) keeps the date of
/// the listing that last returned it: the later listing says nothing about
/// its visibility.
#[test]
fn an_unlisted_internal_project_keeps_its_last_listing_date() {
    let mut f = fx();
    assert!(f.list());
    let old = UnixMillis(UnixMillis::now().0 - 1_700_000);
    gitlab::after_inventory(&mut f.store, &f.hs, old, Some(&all_keys())).unwrap();
    let k = key(105);
    let a = lanternfish_scm::guard::assess(
        &lanternfish_scm::guard::GuardConfig::default(),
        &lanternfish_scm::guard::SweepObservation {
            covered: 1,
            ..Default::default()
        },
    );
    f.store
        .commit_perm_snapshot(
            &PermSnapshot {
                scope: SnapshotScope::Repo { repo: k.clone() },
                as_of: old,
                granularity: Granularity::Repo,
                grants: vec![Grant {
                    subject: Subject::NonExternalAuthenticated,
                    unit: AclUnit::Repo { repo: k.clone() },
                    level: None,
                    evidence_as_of: None,
                }],
                visibility: Some(Visibility::Internal),
                complete: true,
                lossy: Vec::new(),
                identity: f.hs.identity.id.clone(),
            },
            &a,
            None,
            UnixMillis::now(),
        )
        .unwrap();
    // A successful listing now, without docs.
    let rest: Vec<RepoKey> = all_keys().into_iter().filter(|x| x != &k).collect();
    gitlab::after_inventory(&mut f.store, &f.hs, UnixMillis::now(), Some(&rest)).unwrap();
    f.round(false, true);
    let docs = "docs".to_string();
    assert!(f.readable("carol").contains(&docs));
    assert!(
        !f.readable_at("carol", UnixMillis(old.0 + 86_400_000 + 60_000))
            .contains(&docs),
        "an unlisted project was dated by the listing that omitted it"
    );
}

/// Scenario 3 of the live run (docs/status/gitlab-live.md): a round whose
/// own listing succeeded, but whose reconcile and repo sweep take longer
/// than two inventory intervals, still derives the internal path. Its
/// grants are dated by the listing (review M-C), never by the late `t_r`.
/// Before GL§7.5 (a) was amended this derived nothing on every such round:
/// a disclosed but permanent loss on any host whose rounds run long.
#[test]
fn a_long_round_keeps_its_own_listing() {
    let mut f = long_rounds();
    f.setup();
    only_handbook_internal(&mut f);
    for _ in 0..2 {
        assert!(f.list());
        // The reconcile and the paced sweep outlast 2 x 1 s.
        std::thread::sleep(Duration::from_millis(2_300));
        f.round(true, true);
        assert_eq!(f.readable("carol"), ["handbook", "oss"]);
        assert!(f.user_snap(4).complete);
    }
    // Without a listing of its own, the bound applies: nothing derived.
    std::thread::sleep(Duration::from_millis(2_300));
    f.round(false, true);
    assert_eq!(f.readable("carol"), ["oss"]);
    assert!(!f.user_snap(4).complete);
}

/// [`fx`] with 1 s sweep and user intervals: the freshness bound is 2 s,
/// so a 2.3 s pause stands in for a long reconcile and repo sweep.
fn long_rounds() -> Fx {
    fx_config(|t| format!("{t}\n[perms]\nrepo_sweep_interval_s = 1\nuser_sync_interval_s = 1\n"))
}

/// Past the freshness bound (1 s intervals, so 2 s).
fn outlast_the_bound() {
    std::thread::sleep(Duration::from_millis(2_300));
}

/// `max_staleness` of `eval_at` (one day).
const DAY_MS: i64 = 86_400_000;

/// carol's derived grant on handbook (102): its `evidence_as_of`, and the
/// user snapshot's `as_of`.
fn handbook_evidence(f: &Fx) -> (UnixMillis, UnixMillis) {
    let s = f.user_snap(4);
    let g = s
        .grants
        .iter()
        .find(|g| g.unit.repo() == &key(102))
        .expect("carol holds a derived grant on handbook");
    (g.evidence_as_of.expect("a derived grant is dated"), s.as_of)
}

/// Review of 0eb1b54, M1: what makes a long round safe is the dating. A
/// long round's derived grant on a project it did not re-read carries the
/// start of the round's listing, not the late `t_r`, and a query stops
/// honouring it at that evidence + `max_staleness` (while the user
/// snapshot itself, 2.3 s younger, would still count).
#[test]
fn a_long_rounds_derived_grant_is_dated_by_its_listing() {
    let mut f = long_rounds();
    f.setup();
    only_handbook_internal(&mut f);
    let before = UnixMillis::now();
    assert!(f.list());
    let after = UnixMillis::now();
    outlast_the_bound();
    f.round(false, true);
    let (ev, as_of) = handbook_evidence(&f);
    assert!(
        before <= ev && ev <= after,
        "dated {} outside the listing [{}, {}]",
        ev.0,
        before.0,
        after.0
    );
    assert!(as_of.0 - ev.0 >= 2_000, "dated by the late user round");
    let hb = "handbook".to_string();
    assert!(
        f.readable_at("carol", UnixMillis(ev.0 + DAY_MS - 1_000))
            .contains(&hb)
    );
    assert!(
        !f.readable_at("carol", UnixMillis(ev.0 + DAY_MS + 1_000))
            .contains(&hb),
        "served past its evidence + max_staleness"
    );
}

/// Review of 0eb1b54, M2 a: handbook goes internal → private just after
/// the round's listing, and the round does not re-read it (no sweep due).
/// It is derived, dated at the listing: served until the next listing
/// resets it, and never past that evidence + `max_staleness`. Operators
/// see the window as `age_ms` of `gitlab_user_round`.
#[test]
fn an_unswept_narrowing_is_served_only_until_the_next_listing() {
    let mut f = long_rounds();
    f.setup();
    only_handbook_internal(&mut f);
    assert!(f.list());
    f.w().projects.get_mut(&102).unwrap().visibility = "private";
    outlast_the_bound();
    f.round(false, true);
    let hb = "handbook".to_string();
    assert!(f.readable("carol").contains(&hb), "the stated window");
    let (ev, _) = handbook_evidence(&f);
    assert!(
        !f.readable_at("carol", UnixMillis(ev.0 + DAY_MS + 1_000))
            .contains(&hb)
    );
    // The next listing sees it private: reset, re-read, not derived.
    assert!(f.list());
    f.round(false, true);
    assert!(!f.readable("carol").contains(&hb));
}

/// Review of 0eb1b54, M2 b: the same narrowing, and this long round's
/// sweep re-reads handbook after it: the fresher read wins, nothing is
/// derived from the older listing.
#[test]
fn a_swept_narrowing_grants_nothing() {
    let mut f = long_rounds();
    f.setup();
    only_handbook_internal(&mut f);
    assert!(f.list());
    f.w().projects.get_mut(&102).unwrap().visibility = "private";
    outlast_the_bound();
    f.round(true, true);
    assert!(!f.readable("carol").contains(&"handbook".to_string()));
}

/// Review of 0eb1b54, M2 b (the held case): the sweep re-reads handbook
/// as private while every `members/all` empties at once, so the fleet
/// guard holds the sweep as suspect and handbook's current snapshot keeps
/// its internal grant. A held re-read still contradicts the listing: the
/// round derives no internal grant for handbook.
#[test]
fn a_narrowing_the_guard_holds_grants_nothing() {
    let mut f = long_rounds();
    f.setup();
    only_handbook_internal(&mut f);
    assert!(f.list());
    {
        let mut w = f.w();
        w.projects.get_mut(&102).unwrap().visibility = "private";
        let all: BTreeSet<i64> = w.projects.keys().copied().collect();
        w.members_hidden = all;
    }
    outlast_the_bound();
    // One round: the listing above said internal; its sweep reads private.
    f.round(true, true);
    let held = f
        .store
        .current_snapshot(&SnapshotScope::Repo { repo: key(102) })
        .unwrap()
        .unwrap();
    assert!(
        held.grants
            .iter()
            .any(|g| g.subject == Subject::NonExternalAuthenticated),
        "precondition: the guard held handbook's narrowing"
    );
    assert!(!f.readable("carol").contains(&"handbook".to_string()));
}

/// A listing older than two inventory intervals counts as stale, unless it
/// is the round's own (see [`a_long_round_keeps_its_own_listing`]).
#[test]
fn old_listing_counts_as_stale() {
    let mut f = fx();
    f.setup();
    only_handbook_internal(&mut f);
    let old = UnixMillis(UnixMillis::now().0 - 3 * 900_000);
    gitlab::after_inventory(&mut f.store, &f.hs, old, Some(&all_keys())).unwrap();
    // The round's own listing: derived, and dated by its evidence (the
    // newer of that old listing and handbook's own repo read), never by
    // the round.
    f.round(false, true);
    assert_eq!(f.readable("carol"), ["handbook", "oss"]);
    let repo_read = f
        .store
        .current_snapshot(&SnapshotScope::Repo { repo: key(102) })
        .unwrap()
        .unwrap()
        .as_of;
    assert_eq!(handbook_evidence(&f).0, old.max(repo_read));
    // The next round has no listing of its own, only that old one.
    f.round(false, true);
    assert_eq!(f.readable("carol"), ["oss"]);
    assert!(!f.user_snap(4).complete);
}

/// A narrowing that lands between `t_r` and a user's Sudo listing: that
/// repo's derived grant is withheld by the store's reset rule, the
/// snapshot is incomplete. The narrowing may land in `t_r`'s own
/// millisecond: a tie is withheld too (F4, perm-freshness; this test once
/// failed on such a tie). The tie itself is pinned deterministically by
/// `store::tests::ties_with_a_reset_or_a_deny_are_withheld`.
#[test]
fn narrowing_after_t_r_is_withheld() {
    let mut f = fx();
    f.setup();
    assert!(f.readable("alice").contains(&"docs".to_string()));
    let meta = RepoMeta {
        key: key(105),
        repo_id: format!("{HOST}/acme/docs"),
        clone_url: format!("{ORIGIN}/acme/docs.git"),
        default_branch: Some("refs/heads/main".into()),
        visibility: Visibility::Private,
        archived: false,
        disabled: false,
        fork_of: None,
        repository_access_private: false,
        guest_audience: Default::default(),
        etag: None,
        updated_at: None,
    };
    f.w().narrow = Some(NarrowOnSudo {
        account: 2,
        store: f.cfg.store_path(),
        meta,
    });
    f.round(false, true);
    assert!(f.w().narrow.is_none(), "the narrowing ran");
    let s = f.user_snap(2);
    assert!(!s.grants.iter().any(|g| g.unit.repo() == &key(105)));
    assert!(!s.complete);
    assert!(!f.readable("alice").contains(&"docs".to_string()));
    assert_eq!(f.state(105).1, PermState::Pending);
}

/// One account whose Sudo is refused while the self-Sudo works is skipped
/// (its snapshot ages); the others proceed. Every Sudo refused (the token
/// at fault): the round commits nothing.
#[test]
fn one_refused_sudo_skips_only_that_account() {
    let mut f = fx();
    f.setup();
    let bob_before = f.user_snap(3).snapshot_id;
    f.w().sudo_refused.insert(3);
    f.w().projects.get_mut(&101).unwrap().members.remove(&2);
    f.round(false, true);
    assert!(!f.readable("alice").contains(&"core".to_string()));
    assert_eq!(f.user_snap(3).snapshot_id, bob_before);
    assert!(f.readable("bob").contains(&"core".to_string()));
    // Sudo broken for everyone, the self-Sudo included.
    let ids: Vec<i64> = [2, 4, 5, 6, 8]
        .iter()
        .map(|a| f.user_snap(*a).snapshot_id)
        .collect();
    let core = AclUnit::Repo { repo: key(101) };
    let susp = f.store.suspensions(&core).unwrap();
    {
        let mut w = f.w();
        w.sudo_broken = true;
        w.projects.get_mut(&104).unwrap().members.remove(&5);
    }
    f.round(false, true);
    let after: Vec<i64> = [2, 4, 5, 6, 8]
        .iter()
        .map(|a| f.user_snap(*a).snapshot_id)
        .collect();
    assert_eq!(ids, after, "nothing committed");
    assert_eq!(f.store.suspensions(&core).unwrap(), susp);
    assert!(f.readable("dave").contains(&"secret".to_string()));
}

/// The token breaks mid-round, after the self-check passed: the user
/// listings already taken are not committed either (GL§7.4: the token is
/// at fault, commit nothing this round).
#[test]
fn token_breaking_mid_round_commits_nothing() {
    let mut f = fx();
    f.setup();
    let ids: Vec<i64> = [2, 3, 4, 6, 8]
        .iter()
        .map(|a| f.user_snap(*a).snapshot_id)
        .collect();
    {
        let mut w = f.w();
        // Accounts go in id order: alice (2) and bob (3) are listed
        // before dave (5) breaks the token.
        w.break_sudo_at = Some(5);
        w.projects.get_mut(&101).unwrap().members.remove(&2);
    }
    f.round(false, true);
    assert!(f.w().sudo_broken, "the token broke during the round");
    let after: Vec<i64> = [2, 3, 4, 6, 8]
        .iter()
        .map(|a| f.user_snap(*a).snapshot_id)
        .collect();
    assert_eq!(ids, after, "nothing committed");
    let core = AclUnit::Repo { repo: key(101) };
    assert!(f.store.suspensions(&core).unwrap().is_empty());
    assert!(f.readable("alice").contains(&"core".to_string()));
}

/// A suspension stays while the account's listings are incomplete (here:
/// the inventory went stale): an incomplete listing that omits the repo is
/// no evidence either way, so committing it must not lift the suspension.
#[test]
fn incomplete_listing_keeps_a_suspension() {
    let mut f = fx();
    f.setup();
    only_handbook_internal(&mut f);
    f.w().projects.get_mut(&101).unwrap().members.remove(&3);
    f.round(false, true);
    assert!(!f.readable("bob").contains(&"core".to_string()));
    f.w().inventory_fails = true;
    f.hs = f.restart();
    assert!(!f.list());
    f.round(false, true);
    assert!(!f.user_snap(3).complete);
    let core = AclUnit::Repo { repo: key(101) };
    assert_eq!(
        f.store.suspensions(&core).unwrap(),
        vec![("account".to_string(), "3".to_string())]
    );
    assert!(!f.readable("bob").contains(&"core".to_string()));
}

/// Only an open (`active`/`quarantined`), permission-`ok` internal repo is
/// on the internal path: a suspended one, or one narrowed and widened back
/// before its next sweep (`active`, permissions `pending`), is not derived
/// into any user snapshot, though its last repo snapshot still says
/// "internal".
#[test]
fn internal_path_skips_repos_that_are_not_open() {
    let mut f = fx();
    f.setup();
    assert!(f.readable("carol").contains(&"docs".to_string()));
    f.store
        .set_repo_state(&key(105), RepoState::Suspended, "test", UnixMillis::now())
        .unwrap();
    let docs = f
        .store
        .current_snapshot(&SnapshotScope::Repo { repo: key(105) })
        .unwrap()
        .unwrap();
    assert!(
        docs.grants
            .iter()
            .any(|g| g.subject == lanternfish_scm::model::Subject::NonExternalAuthenticated)
    );
    f.round(false, true);
    for a in [2, 3, 4, 5, 6] {
        assert!(
            !f.user_snap(a)
                .grants
                .iter()
                .any(|g| g.unit.repo() == &key(105)),
            "{a}"
        );
    }
}

#[test]
fn internal_path_skips_a_repo_widened_back_before_its_sweep() {
    let mut f = fx();
    f.setup();
    f.w().projects.get_mut(&105).unwrap().visibility = "private";
    assert!(f.list());
    f.w().projects.get_mut(&105).unwrap().visibility = "internal";
    assert!(f.list());
    assert_eq!(f.state(105), (RepoState::Active, PermState::Pending));
    // Its targeted sync fails, so it is still pending at the user round.
    f.w().members_fail.insert(105);
    f.round(false, true);
    assert_eq!(f.state(105), (RepoState::Active, PermState::Pending));
    for a in [2, 3, 4, 5, 6] {
        assert!(
            !f.user_snap(a)
                .grants
                .iter()
                .any(|g| g.unit.repo() == &key(105)),
            "{a}"
        );
    }
}

/// internal → private and enabled → private narrow at the listing, before
/// any permission call.
#[test]
fn narrowing_in_the_listing_is_immediate() {
    let mut f = fx();
    f.setup();
    f.w().projects.get_mut(&105).unwrap().visibility = "private";
    f.w().projects.get_mut(&103).unwrap().ral = "private";
    let calls = f.w().calls;
    assert!(f.list());
    assert_eq!(
        f.w().calls,
        calls + 4,
        "the inventory's self-check (`/user`, `/users/:id`) and the listing (two pages), no permission call"
    );
    for p in ALL {
        let r = f.readable(p);
        assert!(!r.contains(&"docs".to_string()), "{p}");
        assert!(!r.contains(&"oss".to_string()), "{p}");
    }
    assert_eq!(f.state(105).1, PermState::Pending);
    assert_eq!(f.state(103).1, PermState::Pending);
    // Their next snapshots: no members, no pseudo-subject.
    f.round(false, true);
    for p in ALL {
        let r = f.readable(p);
        assert!(!r.contains(&"docs".to_string()), "{p}");
        assert!(!r.contains(&"oss".to_string()), "{p}");
    }
}

/// Sudo broken because the token was demoted: the self-check stops the
/// round, nothing changes; then D4 removes every unit at `max_staleness`,
/// the public one included (F1, perm-freshness: no read since says it is
/// still public).
#[test]
fn demoted_token_changes_nothing_then_d4() {
    let mut f = fx();
    f.setup();
    let before: Vec<Vec<String>> = ALL.iter().map(|p| f.readable(p)).collect();
    let alice = f.user_snap(2).snapshot_id;
    {
        let mut w = f.w();
        w.admin_demoted = true;
        w.projects.get_mut(&101).unwrap().members.clear();
        w.users.get_mut(&2).unwrap().state = "blocked";
    }
    f.round(true, true);
    let after: Vec<Vec<String>> = ALL.iter().map(|p| f.readable(p)).collect();
    assert_eq!(before, after);
    assert_eq!(f.user_snap(2).snapshot_id, alice);
    let later = UnixMillis(UnixMillis::now().0 + 86_401_000);
    assert!(f.readable_at("alice", later).is_empty());
    assert!(f.readable_at("carol", later).is_empty());
}

/// A token whose view narrowed (members/all suddenly empty everywhere): a
/// suspect sweep. Nothing destructive is committed and no grant is added.
#[test]
fn narrowed_token_is_a_suspect_sweep() {
    let mut f = fx();
    f.setup();
    let core_before = f
        .store
        .current_snapshot(&SnapshotScope::Repo { repo: key(101) })
        .unwrap()
        .unwrap();
    {
        let mut w = f.w();
        for id in [101, 102, 106, 107] {
            w.members_hidden.insert(id);
        }
        // An addition the suspect sweep must not commit.
        w.projects.get_mut(&104).unwrap().members.insert(2, 30);
    }
    f.round(true, false);
    let core_after = f
        .store
        .current_snapshot(&SnapshotScope::Repo { repo: key(101) })
        .unwrap()
        .unwrap();
    assert_eq!(core_before.snapshot_id, core_after.snapshot_id);
    assert_eq!(core_before.grants, core_after.grants);
    let secret = f
        .store
        .current_snapshot(&SnapshotScope::Repo { repo: key(104) })
        .unwrap()
        .unwrap();
    assert!(
        !secret
            .grants
            .iter()
            .any(|g| g.subject == lanternfish_scm::model::Subject::Account("2".into()))
    );
    assert!(!f.readable("alice").contains(&"secret".to_string()));
}

/// Pending deletion: `gone` after two listings; restored: revived, and
/// readable again after its targeted sync.
#[test]
fn pending_deletion_is_gone_after_two_listings_and_revived() {
    let mut f = fx();
    f.setup();
    f.w().projects.get_mut(&107).unwrap().pending_deletion = true;
    assert!(f.list());
    assert_eq!(f.state(107).0, RepoState::Active);
    assert!(f.list());
    assert_eq!(f.state(107).0, RepoState::Gone);
    assert!(!f.readable("alice").contains(&"old".to_string()));
    f.w().projects.get_mut(&107).unwrap().pending_deletion = false;
    assert!(f.list());
    assert_eq!(f.state(107), (RepoState::Active, PermState::Pending));
    f.round(false, false);
    assert!(f.readable("alice").contains(&"old".to_string()));
}

/// A restart between rounds keeps every state (the store is the truth;
/// nothing is derived until the new process lists the host).
#[test]
fn restart_keeps_every_state() {
    let mut f = fx();
    f.setup();
    let before: Vec<Vec<String>> = ALL.iter().map(|p| f.readable(p)).collect();
    f.hs = f.restart();
    f.store = Store::open(&f.cfg.store_path()).unwrap();
    let after: Vec<Vec<String>> = ALL.iter().map(|p| f.readable(p)).collect();
    assert_eq!(before, after);
    let sync::Adapter::GitLab(s) = &f.hs.adapter else {
        panic!("gitlab adapter");
    };
    assert_eq!(
        s.last_inventory(),
        None,
        "nothing listed by this process yet"
    );
    assert!(f.list());
    f.round(true, true);
    let again: Vec<Vec<String>> = ALL.iter().map(|p| f.readable(p)).collect();
    assert_eq!(before, again);
}

/// Two principals with the same own state get identical answers while a
/// project hidden from both changes members, visibility, repository access
/// and name (L16; compared on the evaluated view, the input of every
/// response).
#[test]
fn same_own_state_same_answers_while_a_hidden_project_changes() {
    let mut f = fx();
    f.setup();
    let same = |f: &Fx| {
        let now = UnixMillis::now();
        assert_eq!(f.eval_at("carol", now), f.eval_at("erin", now));
        let (c, e) = (f.user_snap(4), f.user_snap(6));
        assert_eq!((c.complete, &c.lossy), (e.complete, &e.lossy));
    };
    same(&f);
    let steps: [&dyn Fn(&mut World); 4] = [
        &|w| {
            w.projects.get_mut(&104).unwrap().members.insert(5, 50);
        },
        &|w| {
            w.projects.get_mut(&104).unwrap().ral = "disabled";
        },
        &|w| {
            let p = w.projects.get_mut(&104).unwrap();
            p.ral = "private";
            p.path = "acme/secret-renamed";
        },
        &|w| {
            w.projects.get_mut(&104).unwrap().pending_deletion = true;
        },
    ];
    for step in steps {
        step(&mut f.w());
        assert!(f.list());
        f.round(true, true);
        same(&f);
    }
}

/// GL§6.2: same-project MR sources only (a fork's branch is never one);
/// a host error is "not known now", a throttle passes through.
#[test]
fn open_mr_sources_are_same_project_only() {
    let mut f = fx();
    f.setup();
    let prs = gitlab::pr_sources(&f.hs).expect("a GitLab host has MR sources");
    let rec = f.store.repo(&key(101)).unwrap().unwrap();
    let meta = lanternfish_scm::reconcile::meta_of(&rec);
    assert_eq!(
        prs.open_pr_sources(&meta).unwrap(),
        Some(vec!["refs/heads/feature-x".to_string()])
    );
    f.w().mr_status = Some(500);
    assert_eq!(prs.open_pr_sources(&meta).unwrap(), None);
    f.w().mr_status = Some(429);
    assert!(matches!(
        prs.open_pr_sources(&meta),
        Err(HostError::Throttled { .. })
    ));
    // A repo of another host is not this host's to answer.
    let mut other = meta.clone();
    other.key = RepoKey::new(
        HostId::new("elsewhere").unwrap(),
        HostRepoId::new("101").unwrap(),
    );
    f.w().mr_status = None;
    assert_eq!(prs.open_pr_sources(&other).unwrap(), None);
}

/// IdP-linked accounts (no operator link) get a user round too (GL§7.8):
/// their internal path and deny evidence.
#[test]
fn idp_linked_accounts_get_user_rounds() {
    let mut f = fx();
    f.setup();
    let p = PrincipalId("oidc:frank".into());
    // frank (id 9) exists on the host, is a member of nothing.
    f.w().users.insert(
        9,
        User {
            state: "active",
            external: false,
            locked: false,
            admin: false,
        },
    );
    f.store
        .assert_idp_link(
            &p,
            &HostId::new(HOST).unwrap(),
            "9",
            UnixMillis(UnixMillis::now().0 + 3_600_000),
            UnixMillis(1018),
            UnixMillis::now(),
        )
        .unwrap();
    f.round(false, true);
    let s = f.user_snap(9);
    assert!(s.complete);
    let got: BTreeSet<String> = s.grants.iter().map(|g| name(g.unit.repo())).collect();
    assert_eq!(got, BTreeSet::from(["docs".into(), "handbook".into()]));
}

/// R124 B1 (control): an enrolled link (`principal add`, an `'operator'`
/// row in the store, not in the config) is probed by the real user round
/// and gets a user snapshot; a revoked one is not probed.
#[test]
fn r124_enrolled_links_get_user_rounds() {
    let mut f = fx();
    f.setup();
    let active = User {
        state: "active",
        external: false,
        locked: false,
        admin: false,
    };
    f.w().users.insert(9, active);
    f.w().users.insert(
        10,
        User {
            state: "active",
            external: false,
            locked: false,
            admin: false,
        },
    );
    enrolled_link::enroll(&mut f.store, &f.cfg, "frank", HOST, "9");
    enrolled_link::enroll(&mut f.store, &f.cfg, "gina", HOST, "10");
    enrolled_link::revoke(&mut f.store, &f.cfg, "gina");
    f.round(false, true);
    let s = f.user_snap(9);
    assert!(s.complete);
    let got: BTreeSet<String> = s.grants.iter().map(|g| name(g.unit.repo())).collect();
    assert_eq!(got, BTreeSet::from(["docs".into(), "handbook".into()]));
    assert!(
        enrolled_link::user_snap(&f.store, HOST, "10").is_none(),
        "a revoked enrolled link was probed"
    );
    assert!(enrolled_link::probed(&f.store, "frank", HOST));
}

/// F7 (D45.1) through the daemon, on 19.6.2: a Guest reads a public
/// project's members-only code (granted repo-side, external or not) and an
/// internal one's when not external (granted by the user round); never a
/// private project's. With `user_listing_denies` on, the grants survive
/// further user rounds (the level-10 listing is deny evidence's view too),
/// and turning the account external takes the internal one away at its
/// next user round.
#[test]
fn guests_read_members_only_code_where_gitlab_serves_it() {
    let mut f = fx();
    {
        let mut w = f.w();
        let mk = |path, visibility, members: &[(i64, i64)]| Proj {
            path,
            visibility,
            ral: "private",
            pending_deletion: false,
            members: members.iter().copied().collect(),
            mrs: vec![],
        };
        w.projects
            .insert(108, mk("acme/site", "public", &[(6, 10), (8, 10)]));
        w.projects
            .insert(109, mk("acme/int", "internal", &[(6, 10), (8, 10)]));
        w.projects
            .insert(110, mk("acme/priv", "private", &[(6, 10), (8, 10)]));
    }
    let ids = |f: &Fx, p: &str| -> BTreeSet<i64> {
        f.eval_at(p, UnixMillis::now())
            .units
            .keys()
            .map(|u| u.repo().repo.as_str().parse().unwrap())
            .filter(|id| (108..=110).contains(id))
            .collect()
    };
    f.setup();
    assert_eq!(ids(&f, "erin"), BTreeSet::from([108, 109]));
    assert_eq!(ids(&f, "xavier"), BTreeSet::from([108]));
    for p in ["alice", "bob", "carol", "dave", "nolink"] {
        assert!(ids(&f, p).is_empty(), "{p}");
    }
    let repo = |f: &Fx, id: i64| {
        f.store
            .current_snapshot(&SnapshotScope::Repo { repo: key(id) })
            .unwrap()
            .unwrap()
    };
    // Public: granted repo-side, nothing withheld. Internal: not granted
    // repo-side, granted by the user round; from 19.6 not withheld either,
    // so the host is not marked lossy for everyone (R9).
    assert!(repo(&f, 108).complete);
    assert!(repo(&f, 109).complete, "{:?}", repo(&f, 109).lossy);
    for p in ["erin", "alice"] {
        let facts = f.store.perm_facts(&PrincipalId(p.into())).unwrap();
        assert!(
            facts.hosts.values().all(|h| !h.lossy),
            "{p}: {:?}",
            facts.hosts
        );
    }
    for a in [6, 8] {
        assert!(f.user_snap(a).complete, "{a}");
    }
    for _ in 0..2 {
        f.round(true, true);
        assert_eq!(ids(&f, "erin"), BTreeSet::from([108, 109]));
        assert_eq!(ids(&f, "xavier"), BTreeSet::from([108]));
        for id in 108..=110 {
            let u = AclUnit::Repo { repo: key(id) };
            assert!(f.store.suspensions(&u).unwrap().is_empty(), "{id}");
        }
    }
    f.w().users.get_mut(&6).unwrap().external = true;
    f.round(false, true);
    assert_eq!(ids(&f, "erin"), BTreeSet::from([108]));
}

/// F7 review finding 1 (HIGH): a project leaving a Guest cell loses its
/// Guest readers at the listing that sees the move, before any sweep or
/// user round, with `user_listing_denies` on and off. Every members-only
/// cell is `private` to the store, and public members-only -> internal
/// enabled even widens the visibility, so the reset follows the Guest
/// audience. Afterwards the rounds grant exactly what GitLab serves.
#[test]
fn leaving_a_guest_cell_revokes_at_the_listing() {
    let off = |t: String| {
        assert!(t.contains("user_listing_denies = true"));
        t.replacen(
            "user_listing_denies = true",
            "user_listing_denies = false",
            1,
        )
    };
    let ids = |f: &Fx, p: &str| -> BTreeSet<i64> {
        f.eval_at(p, UnixMillis::now())
            .units
            .keys()
            .map(|u| u.repo().repo.as_str().parse().unwrap())
            .filter(|id| (108..=110).contains(id))
            .collect()
    };
    // (project, new visibility, new repository access, erin after, xavier after)
    let moves: [(i64, &str, &str, bool, bool); 4] = [
        // Public members-only -> internal members-only: the external Guest
        // stops reading; the other one reads again through the user round.
        (108, "internal", "private", true, false),
        // Public members-only -> internal enabled (a visibility widening):
        // the same, erin through the internal path.
        (108, "internal", "enabled", true, false),
        // Public members-only -> private.
        (108, "private", "private", false, false),
        // Internal members-only -> private.
        (109, "private", "private", false, false),
    ];
    for denies in [true, false] {
        for (id, vis, ral, erin_after, xavier_after) in moves {
            let at = format!("denies={denies} {id} -> {vis}/{ral}");
            let mut f = if denies { fx() } else { fx_config(off) };
            {
                let mut w = f.w();
                let mk = |path, visibility, members: &[(i64, i64)]| Proj {
                    path,
                    visibility,
                    ral: "private",
                    pending_deletion: false,
                    members: members.iter().copied().collect(),
                    mrs: vec![],
                };
                w.projects
                    .insert(108, mk("acme/site", "public", &[(6, 10), (8, 10)]));
                w.projects
                    .insert(109, mk("acme/int", "internal", &[(6, 10), (8, 10)]));
                w.projects
                    .insert(110, mk("acme/priv", "private", &[(6, 10), (8, 10)]));
            }
            f.setup();
            assert_eq!(ids(&f, "erin"), BTreeSet::from([108, 109]), "{at}");
            assert_eq!(ids(&f, "xavier"), BTreeSet::from([108]), "{at}");
            {
                let mut w = f.w();
                let p = w.projects.get_mut(&id).unwrap();
                p.visibility = vis;
                p.ral = ral;
            }
            assert!(f.list(), "{at}");
            // Right after the listing: neither the repo-scope grant nor the
            // user-scope one.
            assert!(!ids(&f, "erin").contains(&id), "{at}: erin");
            assert!(!ids(&f, "xavier").contains(&id), "{at}: xavier");
            assert_eq!(f.state(id).1, PermState::Pending, "{at}");
            // A read in the reset's own millisecond is withheld (a tie may
            // have seen the state that ended): list again past it, then
            // let the rounds answer.
            std::thread::sleep(Duration::from_millis(5));
            assert!(f.list(), "{at}");
            f.round(true, true);
            assert_eq!(ids(&f, "erin").contains(&id), erin_after, "{at}: erin");
            assert_eq!(
                ids(&f, "xavier").contains(&id),
                xavier_after,
                "{at}: xavier"
            );
            // The other Guest projects are untouched.
            let other = if id == 108 { 109 } else { 108 };
            assert!(ids(&f, "erin").contains(&other), "{at}: erin keeps {other}");
        }
    }
}

/// F7 review, follow-up: a repo sweep that sees a project narrow before
/// any listing does (leaving a Guest cell, or an internal project made
/// private) resets it at once, so the user-scope grants from the old state
/// (Guest, internal path) end with the sweep, not at the next listing or
/// user round; `user_listing_denies` on and off. The account's next user round
/// then grants what GitLab serves.
#[test]
fn a_sweep_that_sees_a_project_leave_a_guest_cell_revokes_at_once() {
    let off = |t: String| {
        assert!(t.contains("user_listing_denies = true"));
        t.replacen(
            "user_listing_denies = true",
            "user_listing_denies = false",
            1,
        )
    };
    let ids = |f: &Fx, p: &str| -> BTreeSet<i64> {
        f.eval_at(p, UnixMillis::now())
            .units
            .keys()
            .map(|u| u.repo().repo.as_str().parse().unwrap())
            .filter(|id| (108..=111).contains(id))
            .collect()
    };
    // (project, new visibility, new repository access, erin after her round)
    let moves: [(i64, &str, &str, bool); 4] = [
        (108, "internal", "private", true),
        (108, "private", "private", false),
        (109, "private", "private", false),
        // An internal project made private (no Guest cell): erin's
        // internal-path grant ends with the sweep too.
        (111, "private", "enabled", false),
    ];
    for denies in [true, false] {
        for (id, vis, ral, erin_after) in moves {
            let at = format!("denies={denies} {id} -> {vis}/{ral}");
            let mut f = if denies { fx() } else { fx_config(off) };
            {
                let mut w = f.w();
                let mk = |path, visibility, members: &[(i64, i64)]| Proj {
                    path,
                    visibility,
                    ral: "private",
                    pending_deletion: false,
                    members: members.iter().copied().collect(),
                    mrs: vec![],
                };
                w.projects
                    .insert(108, mk("acme/site", "public", &[(6, 10), (8, 10)]));
                w.projects
                    .insert(109, mk("acme/int", "internal", &[(6, 10), (8, 10)]));
                w.projects
                    .insert(110, mk("acme/priv", "private", &[(6, 10), (8, 10)]));
                let mut open = mk("acme/intopen", "internal", &[]);
                open.ral = "enabled";
                w.projects.insert(111, open);
            }
            f.setup();
            assert_eq!(ids(&f, "erin"), BTreeSet::from([108, 109, 111]), "{at}");
            assert_eq!(ids(&f, "xavier"), BTreeSet::from([108]), "{at}");
            // Both accounts hold a user-scope grant on 108 (the listing at
            // Guest), and erin one on 109 and on 111 (the internal path).
            let user_units = |f: &Fx, a: i64| -> BTreeSet<i64> {
                f.user_snap(a)
                    .grants
                    .iter()
                    .map(|g| g.unit.repo().repo.as_str().parse().unwrap())
                    .collect()
            };
            assert!(user_units(&f, 8).contains(&108), "{at}");
            assert!(user_units(&f, 6).contains(&id), "{at}");
            {
                let mut w = f.w();
                let p = w.projects.get_mut(&id).unwrap();
                p.visibility = vis;
                p.ral = ral;
            }
            // A sweep only: no listing, no user round.
            f.round(true, false);
            assert!(!ids(&f, "erin").contains(&id), "{at}: erin");
            assert!(!ids(&f, "xavier").contains(&id), "{at}: xavier");
            assert!(!user_units(&f, 6).contains(&id), "{at}: erin's user grant");
            assert!(
                !user_units(&f, 8).contains(&id),
                "{at}: xavier's user grant"
            );
            // The sweep's own snapshot committed: the repo is not left
            // pending.
            assert_ne!(f.state(id).1, PermState::Pending, "{at}");
            // The next user round grants what GitLab serves.
            f.round(false, true);
            assert_eq!(ids(&f, "erin").contains(&id), erin_after, "{at}: erin");
            assert!(!ids(&f, "xavier").contains(&id), "{at}: xavier");
            // The listing that follows finds nothing more to reset.
            assert!(f.list(), "{at}");
            assert_ne!(f.state(id).1, PermState::Pending, "{at}");
        }
    }
}

/// F7 re-review M1: private -> internal members-only seen by a sweep only
/// (no listing) is recorded, erin's user round grants it, and the move
/// back to private resets at once, whether a sweep or a listing sees it
/// first; `user_listing_denies` on and off.
#[test]
fn widen_seen_by_a_sweep_then_narrow_resets() {
    let off = |t: String| {
        assert!(t.contains("user_listing_denies = true"));
        t.replacen(
            "user_listing_denies = true",
            "user_listing_denies = false",
            1,
        )
    };
    let has = |f: &Fx, p: &str| -> bool {
        f.eval_at(p, UnixMillis::now())
            .units
            .keys()
            .any(|u| u.repo().repo.as_str() == "109")
    };
    for denies in [true, false] {
        for sweep_first in [true, false] {
            let at = format!("denies={denies} sweep_first={sweep_first}");
            let mut f = if denies { fx() } else { fx_config(off) };
            f.w().projects.insert(
                109,
                Proj {
                    path: "acme/int",
                    visibility: "private",
                    ral: "private",
                    pending_deletion: false,
                    members: [(6, 10)].into_iter().collect(),
                    mrs: vec![],
                },
            );
            f.setup();
            assert!(!has(&f, "erin"), "{at}");
            // Internal members-only, seen by a sweep only.
            f.w().projects.get_mut(&109).unwrap().visibility = "internal";
            f.round(true, false);
            std::thread::sleep(Duration::from_millis(5));
            f.round(false, true);
            assert!(has(&f, "erin"), "{at}: granted from the sweep's read");
            // Back to private.
            f.w().projects.get_mut(&109).unwrap().visibility = "private";
            if sweep_first {
                f.round(true, false);
            } else {
                assert!(f.list(), "{at}");
            }
            assert!(!has(&f, "erin"), "{at}: reset at once");
            let s = f.user_snap(6);
            assert!(
                !s.grants
                    .iter()
                    .any(|g| g.unit.repo().repo.as_str() == "109"),
                "{at}: erin's user grant"
            );
        }
    }
}

// ------------------------------------- R52 phase A, part 2 (unbuilt)
//
// docs/status/hidden-activity-freeze.md, "R52 design, part 2": a repo
// whose own permission read fails never blocks its host's sweep (its
// grants age on their own evidence); a sweep whose coverage is unknown
// (stopped, throttled, credential failed) still does not finish. Shown on
// GitLab, whose round runs in a test; the rule is every host's.

impl Fx {
    fn last_sweep(&self) -> Option<UnixMillis> {
        self.store
            .perm_facts(&PrincipalId("alice".into()))
            .unwrap()
            .hosts[&HostId::new(HOST).unwrap()]
            .last_repo_sweep
    }

    fn repo_as_of(&self, id: i64) -> UnixMillis {
        self.store
            .current_snapshot(&SnapshotScope::Repo { repo: key(id) })
            .unwrap()
            .unwrap()
            .as_of
    }
}

/// One repo's failed read finishes the sweep; that repo's snapshot (and
/// so its evidence) does not move, the others' do.
#[test]
fn one_failed_repo_does_not_block_its_hosts_sweep() {
    let mut f = fx();
    f.setup();
    let before = f.last_sweep().expect("the setup sweep finished");
    let (core, oss) = (f.repo_as_of(101), f.repo_as_of(103));
    std::thread::sleep(Duration::from_millis(5));
    f.w().members_fail.insert(101);
    f.round(true, false);
    let after = f.last_sweep().unwrap();
    assert!(
        after > before,
        "the sweep did not finish: {before:?} → {after:?}"
    );
    assert_eq!(f.repo_as_of(101), core, "a failed repo's evidence moved");
    assert!(f.repo_as_of(103) > oss, "the others were not re-read");
    // Its grants stand on their own (older) evidence meanwhile.
    assert!(f.readable("alice").contains(&"core".to_string()));
}

/// Review M2: a sweep where every repo's read failed is a host that is
/// down, not a set of per-repo faults: it does not finish (so it neither
/// advances the host's freshness nor satisfies the restore gate).
#[test]
fn a_sweep_where_every_repo_failed_does_not_finish() {
    let mut f = fx();
    f.setup();
    let before = f.last_sweep().expect("the setup sweep finished");
    std::thread::sleep(Duration::from_millis(5));
    let ids: Vec<i64> = f.w().projects.keys().copied().collect();
    f.w().members_fail.extend(ids);
    f.round(true, false);
    assert_eq!(f.last_sweep(), Some(before), "an all-failed sweep finished");
}

/// Coverage unknown (the round stopped before every repo was read): the
/// sweep still does not finish. A guard: holds on main today.
#[test]
fn a_sweep_of_unknown_coverage_still_does_not_finish() {
    let mut f = fx();
    f.setup();
    let before = f.last_sweep().expect("the setup sweep finished");
    std::thread::sleep(Duration::from_millis(5));
    let mut budget = f.hs.budget().unwrap();
    lanternfish_daemon::engine::perm_round(
        &mut f.store,
        &f.hs,
        true,
        false,
        &mut budget,
        &AtomicBool::new(true),
    )
    .unwrap();
    assert_eq!(f.last_sweep(), Some(before));
}

// ---- R61 B2: the clone URL still names the project (repository identity) --

/// R61 B2 (two states). GitLab clones by `path_with_namespace`, and grants
/// are keyed by the numeric project id.
///
/// State 1: project 101 is `acme/core`, alice reads it (and nothing of the
/// project created below), and its `main` is fetched.
/// State 2, before any listing succeeds: 101 is renamed to
/// `acme/core-renamed`, and a new project 202 (dave's only) is created at
/// `acme/core`. A fetch of 101 from its stored clone URL then reaches 202's
/// repository.
///
/// 101 must never take 202's refs (alice would be served 202's code under
/// her grant on 101), and nothing of 202 may reach alice. GitHub refuses
/// the same case with its location check before and after each git
/// exchange (`github_name_reuse_never_fetches_into_the_old_repo`); GitLab
/// does the same by reading the project's id (`sync::location`).
#[test]
fn a_renamed_project_never_fetches_the_project_now_at_its_old_path() {
    let root = tempfile::tempdir().unwrap();
    let r = root.path();
    let mut f = fx();
    f.hs = HostSync::gitlab(
        &f.cfg,
        &f.cfg.hosts[0],
        Arc::new(Fake(f.world.clone())),
        rename_stand::via_local_remotes(f.dir.path(), r, ORIGIN),
    )
    .unwrap();
    let mut first = BTreeMap::new();
    for (id, p) in &world().projects {
        let path = format!("{}.git", p.path);
        first.insert(
            *id,
            rename_stand::bare_with(r, &path, &format!("lft_gl_{id}")),
        );
    }
    let store = f.cfg.store_path();
    let tip = |f: &Fx, id: i64| rename_stand::main_tip(&f.store, &key(id));
    let units = |f: &Fx, p: &str| -> BTreeSet<RepoKey> {
        f.eval_at(p, UnixMillis::now())
            .units
            .keys()
            .map(|u| u.repo().clone())
            .collect()
    };

    // State 1: listed, fetched and swept; alice reads 101.
    rename_stand::one_round(&f.hs, &store);
    assert_eq!(tip(&f, 101).as_deref(), Some(first[&101].as_str()));
    assert!(units(&f, "alice").contains(&key(101)), "alice reads 101");

    // State 2: rename 101, create 202 at its old path; the next listing
    // fails, so the store still holds 101's old clone URL. On disk: 101's
    // repository moves with it, and a new one with other content takes
    // the old path.
    {
        let mut w = f.w();
        w.projects.get_mut(&101).unwrap().path = "acme/core-renamed";
        w.projects.insert(
            202,
            Proj {
                path: "acme/core",
                visibility: "private",
                ral: "enabled",
                pending_deletion: false,
                members: BTreeMap::from([(uid("dave"), 40)]),
                mrs: vec![],
            },
        );
        w.inventory_fails = true;
    }
    rename_stand::rename(r, "acme/core.git", "acme/core-renamed.git");
    let other = rename_stand::bare_with(r, "acme/core.git", "lft_gl_202");
    assert_ne!(other, first[&101]);
    // The control: 106 (not renamed) gets a new commit in the same window.
    let moved = rename_stand::bare_with(r, "acme/vault.git", "lft_gl_106_b");
    rename_stand::make_due(&store, &[key(101), key(106)]);
    rename_stand::one_round(&f.hs, &store);

    // State 2 does fetch (so 101's result below is the check's, not a
    // round that fetched nothing): 106 moved to its new commit.
    assert_eq!(tip(&f, 106).as_deref(), Some(moved.as_str()));
    // 101 kept its own tip: it never took the content now at its old path.
    assert_ne!(
        tip(&f, 101).as_deref(),
        Some(other.as_str()),
        "LEAK: 101 fetched project 202's repository from its old path"
    );
    assert_eq!(tip(&f, 101).as_deref(), Some(first[&101].as_str()));
    assert!(
        rename_stand::holds_no(&f.store, &key(101), &other),
        "LEAK: a 202 commit under 101"
    );
    // Nothing of 202 reaches alice (it is not even listed yet).
    assert!(!units(&f, "alice").contains(&key(202)));
    assert!(f.store.repo(&key(202)).unwrap().is_none());

    // Recovery: the next listing stores 101's new path, and 101 fetches
    // its own new commit there; 202 is listed under its own id, pending,
    // and alice still holds nothing of it.
    let later = rename_stand::bare_with(r, "acme/core-renamed.git", "lft_gl_101_b");
    f.w().inventory_fails = false;
    rename_stand::make_due(&store, &[key(101)]);
    rename_stand::one_round(&f.hs, &store);
    assert_eq!(tip(&f, 101).as_deref(), Some(later.as_str()));
    assert!(rename_stand::holds_no(&f.store, &key(101), &other));
    assert!(!units(&f, "alice").contains(&key(202)));
}

// ---- a newly linked account is probed at the next tick --------------------

/// The number of `user` sweep rows (full user rounds) recorded for the host.
fn user_sweeps(store: &Path) -> i64 {
    let c =
        rusqlite::Connection::open_with_flags(store, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    c.query_row(
        "SELECT COUNT(*) FROM sweep WHERE host_id = ?1 AND kind = 'user'",
        [HOST],
        |r| r.get(0),
    )
    .unwrap()
}

/// What [`link_after_first_round`] saw.
struct Probed {
    rounds: usize,
    /// The new account's user snapshot, once one appeared.
    snap: Option<lanternfish_scm::store::StoredSnapshot>,
    /// Host calls from the link until the loop stopped.
    calls: usize,
    /// `user` sweep rows when the link was written, and at the end.
    sweeps: (i64, i64),
}

/// Run the sync loop (20 ms tick, user round every 900 s, repo sweep every
/// hour); after its first round, link account 9 to `oidc:frank` through an
/// IdP claim (a new colleague's first sign-in), then watch the store for
/// `watch` or until frank's user snapshot appears.
fn link_after_first_round(f: &Fx, watch: Duration, until_snapshot: bool) -> Probed {
    let claim = |st: &mut Store| {
        st.assert_idp_link(
            &PrincipalId("oidc:frank".into()),
            &HostId::new(HOST).unwrap(),
            "9",
            UnixMillis(UnixMillis::now().0 + 3_600_000),
            UnixMillis(1018),
            UnixMillis::now(),
        )
        .unwrap();
    };
    after_first_round(f, watch, until_snapshot, &claim, &|_| Ok(()))
}

/// [`link_after_first_round`] with the link written by `link`, and
/// `after_inventory` run as each round ends (the sync role's hook).
fn after_first_round(
    f: &Fx,
    watch: Duration,
    until_snapshot: bool,
    link: &(dyn Fn(&mut Store) + Sync),
    after_inventory: &dyn Fn(&mut Store) -> anyhow::Result<()>,
) -> Probed {
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;
    let stop = f.w().stop.clone();
    let rounds = AtomicUsize::new(0);
    let out = Mutex::new((None, 0usize, (0i64, 0i64)));
    let store_path = f.cfg.store_path();
    let world = f.world.clone();
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut st = Store::open(&store_path).unwrap();
            let t0 = Instant::now();
            while rounds.load(Ordering::SeqCst) == 0 && t0.elapsed() < Duration::from_secs(60) {
                std::thread::sleep(Duration::from_millis(10));
            }
            if rounds.load(Ordering::SeqCst) > 0 {
                let before_sweeps = user_sweeps(&store_path);
                let before_calls = world.lock().unwrap().calls;
                link(&mut st);
                let t1 = Instant::now();
                let mut seen = None;
                while t1.elapsed() < watch {
                    if let Some(c) = st.current_snapshot(&user_scope(9)).unwrap() {
                        seen = Some(c);
                        if until_snapshot {
                            break;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                *out.lock().unwrap() = (
                    seen,
                    world.lock().unwrap().calls - before_calls,
                    (before_sweeps, user_sweeps(&store_path)),
                );
            }
            stop.store(true, Ordering::SeqCst);
        });
        let after = |st: &mut Store| {
            after_inventory(st)?;
            rounds.fetch_add(1, Ordering::SeqCst);
            Ok(())
        };
        sync::run_host(
            &f.hs,
            &store_path,
            &Default::default(),
            &stop,
            Duration::from_millis(20),
            Duration::from_secs(3600),
            &after,
        )
        .unwrap();
    });
    let (snap, calls, sweeps) = out.into_inner().unwrap();
    Probed {
        rounds: rounds.load(Ordering::SeqCst),
        snap,
        calls,
        sweeps,
    }
}

/// An active host account with no memberships.
fn active_user() -> User {
    User {
        state: "active",
        external: false,
        locked: false,
        admin: false,
    }
}

/// A GitLab account first linked by an IdP claim after the sync role's
/// first round (a new colleague's first sign-in) is probed at the loop's
/// next tick, not at the next user round (`user_sync_interval_s` away), so
/// the colleague's answers are not "not yet probed" for up to 15 minutes.
/// The probe is not a user round: it records no `user` sweep (restore
/// readiness counts those).
#[test]
fn a_claim_linked_account_is_probed_at_the_next_tick() {
    let f = fx();
    // No projects: the loop's reconcile would otherwise fetch over git.
    f.w().projects.clear();
    f.w().users.insert(9, active_user());
    let got = link_after_first_round(&f, Duration::from_secs(10), true);
    assert_eq!(got.rounds, 1, "one round only");
    let snap = got
        .snap
        .expect("a claim-linked account is probed before the next user round");
    assert!(snap.complete && snap.lossy.is_empty(), "{snap:?}");
    assert!(
        f.w().sudo_listed.contains(&9),
        "the probe listed as the user"
    );
    assert_eq!(got.sweeps.0, got.sweeps.1, "a probe is not a user round");
    let facts = f
        .store
        .perm_facts(&PrincipalId("oidc:frank".into()))
        .unwrap();
    assert_eq!(facts.links[0].user_snapshot.map(|(_, ok)| ok), Some(true));
}

/// Fail closed: a probe the host refuses commits nothing, so the account
/// stays "not yet probed" until a user round succeeds; and it is not
/// retried at every tick (one attempt per account until the next user
/// round), so a refused account costs the host a bounded number of calls.
#[test]
fn a_refused_link_probe_grants_nothing_and_is_not_retried_every_tick() {
    let f = fx();
    f.w().projects.clear();
    f.w().users.insert(9, active_user());
    f.w().sudo_refused.insert(9);
    let got = link_after_first_round(&f, Duration::from_secs(2), false);
    assert_eq!(got.rounds, 1, "one round only");
    assert!(
        got.snap.is_none(),
        "a refused probe committed {:?}",
        got.snap
    );
    // About 100 ticks: one probe (the token's self-check and the refused
    // Sudo, about six calls), not one per tick (hundreds). And a probe did
    // run: the refusal, not the absence of a probe, left no snapshot.
    assert!(got.calls <= 10, "{} host calls after the link", got.calls);
    assert!(got.calls > 0, "no probe ran after the link");
    assert_eq!(got.sweeps.0, got.sweeps.1);
    let facts = f
        .store
        .perm_facts(&PrincipalId("oidc:frank".into()))
        .unwrap();
    assert_eq!(facts.links[0].user_snapshot, None, "still not yet probed");
}

/// Link GitLab account `n` to `oidc:p<n>` through an IdP claim (a first
/// sign-in), after the fixture's round.
fn claim_link(f: &mut Fx, n: i64) {
    f.store
        .assert_idp_link(
            &PrincipalId(format!("oidc:p{n}")),
            &HostId::new(HOST).unwrap(),
            &n.to_string(),
            UnixMillis(UnixMillis::now().0 + 3_600_000),
            UnixMillis(1018),
            UnixMillis::now(),
        )
        .unwrap();
}

/// One sync tick's probe of newly linked accounts.
fn link_probe(f: &mut Fx, budget: &mut lanternfish_scm::cost::Budget) -> usize {
    gitlab::probe_new_links(&mut f.store, &f.hs, budget, &AtomicBool::new(false)).unwrap()
}

/// Fail closed: the probe checks the token first, as a round does. A token
/// that is no longer an active administrator lists nobody (the scripted
/// host would still answer its Sudo listing) and commits nothing.
#[test]
fn a_link_probe_whose_self_check_fails_lists_nobody() {
    let mut f = fx();
    f.setup();
    f.w().users.insert(9, active_user());
    claim_link(&mut f, 9);
    f.w().admin_demoted = true;
    let listed = f.w().sudo_listed.len();
    let mut budget = f.hs.budget().unwrap();
    assert_eq!(link_probe(&mut f, &mut budget), 0);
    assert!(
        !f.w().sudo_listed[listed..].contains(&9),
        "a Sudo listing after a failed self-check"
    );
    assert!(f.store.current_snapshot(&user_scope(9)).unwrap().is_none());
}

/// A probe the budget has no room for makes no host call and leaves the
/// account untried: a later tick with room probes it, rather than the
/// account waiting for the next user round.
#[test]
fn a_link_probe_the_budget_has_no_room_for_is_tried_at_a_later_tick() {
    let mut f = fx();
    f.setup();
    f.w().users.insert(9, active_user());
    claim_link(&mut f, 9);
    let mut budget = f.hs.budget().unwrap();
    let now = UnixMillis::now().0 as f64 / 1000.0;
    budget.throttle(
        &lanternfish_scm::error::BucketId(lanternfish_scm::hosts::gitlab::API.into()),
        Duration::from_secs(3600),
        now,
    );
    let calls = f.w().calls;
    assert_eq!(link_probe(&mut f, &mut budget), 0);
    assert_eq!(f.w().calls, calls, "no room, yet a host call");
    assert!(f.store.current_snapshot(&user_scope(9)).unwrap().is_none());
    let mut budget = f.hs.budget().unwrap();
    assert_eq!(link_probe(&mut f, &mut budget), 1, "not tried again");
    let snap = f.store.current_snapshot(&user_scope(9)).unwrap().unwrap();
    assert!(snap.complete, "{snap:?}");
}

/// The per-tick cap: at most `LINK_PROBE_MAX` accounts at one tick; the
/// rest at the next.
#[test]
fn a_link_probe_takes_at_most_its_cap_per_tick() {
    let mut f = fx();
    f.setup();
    let new: Vec<i64> = (9..9 + gitlab::LINK_PROBE_MAX as i64 + 2).collect();
    for &n in &new {
        f.w().users.insert(n, active_user());
        claim_link(&mut f, n);
    }
    let listed = f.w().sudo_listed.len();
    let mut budget = f.hs.budget().unwrap();
    assert_eq!(link_probe(&mut f, &mut budget), gitlab::LINK_PROBE_MAX);
    // Accounts listed as themselves (a listing may take several pages).
    let who: BTreeSet<i64> = f.w().sudo_listed[listed..].iter().copied().collect();
    assert_eq!(who.len(), gitlab::LINK_PROBE_MAX, "{who:?}");
    let mut budget = f.hs.budget().unwrap();
    assert_eq!(link_probe(&mut f, &mut budget), 2);
    for n in new {
        assert!(f.store.current_snapshot(&user_scope(n)).unwrap().is_some());
    }
}

/// A probe that failed is not repeated at the next tick, but a user round
/// clears the tried set: after it, the probe tries the account again.
#[test]
fn a_user_round_lets_a_failed_link_probe_try_again() {
    let mut f = fx();
    f.setup();
    f.w().users.insert(9, active_user());
    f.w().sudo_refused.insert(9);
    claim_link(&mut f, 9);
    let mut budget = f.hs.budget().unwrap();
    let calls = f.w().calls;
    assert_eq!(link_probe(&mut f, &mut budget), 0);
    assert!(f.w().calls > calls, "no probe ran");
    let calls = f.w().calls;
    assert_eq!(link_probe(&mut f, &mut budget), 0);
    assert_eq!(f.w().calls, calls, "tried again before a user round");
    // The round fails for 9 too (still refused): it only clears the set.
    f.round(false, true);
    assert!(f.store.current_snapshot(&user_scope(9)).unwrap().is_none());
    f.w().sudo_refused.remove(&9);
    let mut budget = f.hs.budget().unwrap();
    assert_eq!(
        link_probe(&mut f, &mut budget),
        1,
        "not tried after the round"
    );
    assert!(f.store.current_snapshot(&user_scope(9)).unwrap().is_some());
}

// ---- an enrolled account is probed at the next tick ------------------------

/// The enrollment key the enrolment tests write and reconcile with.
fn enroll_key() -> lanternfish_scm::store::EnrollKey {
    lanternfish_scm::store::EnrollKey::from_bytes(&[5u8; 32]).unwrap()
}

/// `principal add <name> --link gitlab=<account>`, as the CLI writes it.
fn enroll(st: &mut Store, name: &str, account: i64) {
    let key = enroll_key();
    st.enroll_add(
        &lanternfish_scm::store::EnrollAdd {
            principal_id: format!("eval:{name}"),
            display: name.into(),
            kind: "user".into(),
            token_mac: key.token_mac(name),
            expires_at: UnixMillis::now().0 + 30 * DAY_MS,
            unchecked: false,
            links: vec![(HostId::new(HOST).unwrap(), account.to_string())],
        },
        &key,
        UnixMillis::now(),
    )
    .unwrap();
}

/// `principal revoke eval:<name>`.
fn revoke(st: &mut Store, name: &str) {
    assert!(
        st.enroll_revoke(&format!("eval:{name}"), &enroll_key(), UnixMillis::now())
            .unwrap()
    );
}

/// A team-mode member enrolled with `principal add` after the sync role's
/// first round is probed at the loop's next tick, as an IdP-claimed link
/// is, not at the next user round (`user_sync_interval_s` away). The
/// round-end hook is the sync role's own (the config's and the enrolled
/// links reconciled with the enrollment key), so the enrolment is not
/// applied by the test. The probe is not a user round.
#[test]
fn an_enrolled_account_is_probed_at_the_next_tick() {
    let f = fx();
    f.w().projects.clear();
    f.w().users.insert(9, active_user());
    let key = enroll_key();
    let cfg = f.cfg.clone();
    let apply = |st: &mut Store| {
        identity::apply_with(st, &cfg, &NoResolver, Some(&key), UnixMillis::now())?;
        Ok(())
    };
    let got = after_first_round(
        &f,
        Duration::from_secs(10),
        true,
        &|st| enroll(st, "frank", 9),
        &apply,
    );
    assert_eq!(got.rounds, 1, "one round only");
    let snap = got
        .snap
        .expect("an enrolled account is probed before the next user round");
    assert!(snap.complete && snap.lossy.is_empty(), "{snap:?}");
    assert!(
        f.w().sudo_listed.contains(&9),
        "the probe listed as the user"
    );
    assert_eq!(got.sweeps.0, got.sweeps.1, "a probe is not a user round");
    let facts = f
        .store
        .perm_facts(&PrincipalId("eval:frank".into()))
        .unwrap();
    assert_eq!(facts.links[0].user_snapshot.map(|(_, ok)| ok), Some(true));
}

/// Fail closed: an enrolment revoked before the tick is not probed and
/// grants nothing; the account is not listed as the user at all.
#[test]
fn an_enrolment_revoked_before_the_tick_is_not_probed() {
    let mut f = fx();
    f.setup();
    f.w().users.insert(9, active_user());
    enroll(&mut f.store, "frank", 9);
    revoke(&mut f.store, "frank");
    let listed = f.w().sudo_listed.len();
    let mut budget = f.hs.budget().unwrap();
    assert_eq!(link_probe(&mut f, &mut budget), 0);
    assert!(
        !f.w().sudo_listed[listed..].contains(&9),
        "a revoked enrolment was listed"
    );
    assert!(f.store.current_snapshot(&user_scope(9)).unwrap().is_none());
    let facts = f
        .store
        .perm_facts(&PrincipalId("eval:frank".into()))
        .unwrap();
    assert!(facts.links.is_empty(), "{:?}", facts.links);
}

/// An account re-enrolled to someone else before the tick: the probe's
/// snapshot reaches only the new holder; the revoked one keeps no link.
#[test]
fn a_re_enrolled_account_is_probed_for_its_new_holder_only() {
    let mut f = fx();
    f.setup();
    f.w().users.insert(9, active_user());
    enroll(&mut f.store, "frank", 9);
    revoke(&mut f.store, "frank");
    enroll(&mut f.store, "grace", 9);
    let mut budget = f.hs.budget().unwrap();
    assert_eq!(link_probe(&mut f, &mut budget), 1);
    let old = f
        .store
        .perm_facts(&PrincipalId("eval:frank".into()))
        .unwrap();
    assert!(old.links.is_empty(), "{:?}", old.links);
    let new = f
        .store
        .perm_facts(&PrincipalId("eval:grace".into()))
        .unwrap();
    assert_eq!(new.links[0].user_snapshot.map(|(_, ok)| ok), Some(true));
}

/// Fail closed: an enrolled account whose probe the host refuses gets no
/// snapshot; the member stays "not yet probed".
#[test]
fn a_refused_probe_of_an_enrolled_account_grants_nothing() {
    let mut f = fx();
    f.setup();
    f.w().users.insert(9, active_user());
    f.w().sudo_refused.insert(9);
    enroll(&mut f.store, "frank", 9);
    let calls = f.w().calls;
    let mut budget = f.hs.budget().unwrap();
    assert_eq!(link_probe(&mut f, &mut budget), 0);
    assert!(f.w().calls > calls, "no probe ran");
    assert!(f.store.current_snapshot(&user_scope(9)).unwrap().is_none());
    let facts = f
        .store
        .perm_facts(&PrincipalId("eval:frank".into()))
        .unwrap();
    assert_eq!(facts.links[0].user_snapshot, None, "still not yet probed");
}
