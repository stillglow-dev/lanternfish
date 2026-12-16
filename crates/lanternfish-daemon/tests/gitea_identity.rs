//! R61 B2 on a Gitea host: a repository renamed, and a new one created
//! under its old name, before the next listing. Gitea keys repos by id and
//! clones by `owner/name`, so the old repo's stored clone URL then serves
//! the new repository. A scripted, in-process Gitea (the listing and Get
//! Repository by id; every permission endpoint answers 500, so no grants
//! are derived and the assertions are on what is stored under each key,
//! which is what that key's readers are served) and local bare
//! repositories reached through an `ext::` remote helper. No network.

mod enrolled_link;
mod rename_stand;

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};

use lanternfish_daemon::config::Config;
use lanternfish_daemon::identity::{self, NoResolver};
use lanternfish_daemon::sync::HostSync;
use lanternfish_scm::host::BoxFut;
use lanternfish_scm::http::{Request, Response, Transport, TransportError};
use lanternfish_scm::model::{HostId, HostRepoId, RepoKey, UnixMillis};
use lanternfish_scm::store::Store;
use serde_json::{Value, json};

const ORIGIN: &str = "https://gitea.example.test";
const HOST: &str = "gitea";

#[derive(Debug, Default)]
struct World {
    /// id → `owner/name`.
    repos: BTreeMap<i64, String>,
    listing_fails: bool,
    /// Site accounts, id → login (the admin listing; `Sudo` answers).
    users: BTreeMap<i64, String>,
    /// Logins a `Sudo` request was made as (user rounds).
    sudo_seen: Vec<String>,
}

#[derive(Debug)]
struct Fake(Arc<Mutex<World>>);

fn reply(status: u16, v: Value) -> Response {
    Response {
        status,
        headers: vec![("content-type".into(), "application/json".into())],
        body: serde_json::to_vec(&v).unwrap(),
    }
}

fn row(id: i64, full: &str) -> Value {
    let (o, n) = full.split_once('/').unwrap();
    json!({"id": id, "name": n, "full_name": full, "private": true,
           "owner": {"id": 1, "login": o, "visibility": "public"},
           "default_branch": "main",
           // Never used by the adapter.
           "clone_url": "https://evil.example.test/x.git"})
}

impl Transport for Fake {
    fn origin(&self) -> &str {
        ORIGIN
    }
    fn send<'a>(&'a self, req: Request) -> BoxFut<'a, Result<Response, TransportError>> {
        let mut w = self.0.lock().unwrap();
        let sudo = req
            .headers
            .iter()
            .find(|(k, _)| k == "Sudo")
            .map(|(_, v)| v.expose().to_string());
        if let Some(u) = &sudo {
            w.sudo_seen.push(u.clone());
        }
        let (path, query) = req
            .path_and_query
            .split_once('?')
            .unwrap_or((req.path_and_query.as_str(), ""));
        let user = |login: &str| {
            w.users
                .iter()
                .find(|(_, l)| l.as_str() == login)
                .map(|(i, l)| json!({"id": i, "login": l}))
        };
        let r = if let Some(login) = &sudo {
            // A user round, as `login`: it reads no repository; `/user`
            // names the account.
            match (path, user(login)) {
                ("/api/v1/repos/search", Some(_)) => reply(200, json!({"ok": true, "data": []})),
                ("/api/v1/user", Some(u)) => reply(200, u),
                _ => reply(404, json!({"message": "x"})),
            }
        } else if path == "/api/v1/admin/users" {
            if query.contains("page=1&") {
                let data: Vec<Value> = w
                    .users
                    .iter()
                    .map(|(i, l)| json!({"id": i, "login": l}))
                    .collect();
                reply(200, json!(data))
            } else {
                reply(200, json!([]))
            }
        } else if path == "/api/v1/repos/search" {
            if w.listing_fails {
                reply(500, json!({"message": "x"}))
            } else if query.contains("&page=1&") {
                let data: Vec<Value> = w.repos.iter().map(|(i, f)| row(*i, f)).collect();
                reply(200, json!({"ok": true, "data": data}))
            } else {
                reply(200, json!({"ok": true, "data": []}))
            }
        } else if let Some(id) = path.strip_prefix("/api/v1/repositories/") {
            let id: i64 = id.parse().unwrap();
            match w.repos.get(&id) {
                Some(f) => reply(200, row(id, f)),
                None => reply(404, json!({"message": "not found"})),
            }
        } else {
            // Permissions and everything else: unreadable (no grants).
            reply(500, json!({"message": "x"}))
        };
        Box::pin(std::future::ready(Ok(r)))
    }
}

fn secret(dir: &Path, name: &str, body: &str) -> String {
    let p = dir.join(name);
    std::fs::write(&p, body).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    p.display().to_string()
}

fn config(dir: &Path) -> Config {
    let text = format!(
        r#"
data_dir = "{data}"
roles = ["sync"]

[serve]
listen = "127.0.0.1:0"

[auth]
mode = "static"
static_tokens = "{tokens}"

[[host]]
id = "{HOST}"
kind = "gitea"
base_url = "{ORIGIN}"
sync_identity = {{ cred_kind = "token", secret = "file:{tok}", scopes = ["all"] }}

[[principal]]
id = "alice"
links = {{ {HOST} = {{ id = "7" }} }}
"#,
        data = dir.join("data").display(),
        tokens = secret(dir, "tokens.json", "{\"tokens\":[]}"),
        tok = secret(dir, "gitea.token", "gitea-sync-token\n"),
    );
    let c = Config::parse(&text).unwrap();
    c.validate().unwrap();
    c
}

fn key(id: i64) -> RepoKey {
    RepoKey::new(
        HostId::new(HOST).unwrap(),
        HostRepoId::new(id.to_string()).unwrap(),
    )
}

/// Two states: repo 11 (`acme/app`) is fetched; then it is renamed to
/// `acme/app-old` and a new repo 21 takes `acme/app`, and the listing
/// fails. 11 must never take 21's refs. The next listing recovers: 11
/// fetches its own new commit at its new name, 21 its own content under
/// its own id. 12 is the control that state 2 fetches at all.
#[test]
fn gitea_renamed_repo_never_fetches_the_repo_now_at_its_old_name() {
    let dir = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let r = root.path();
    let cfg = config(dir.path());
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    let world = Arc::new(Mutex::new(World {
        repos: BTreeMap::from([(11, "acme/app".into()), (12, "acme/site".into())]),
        listing_fails: false,
        ..World::default()
    }));
    let hs = HostSync::rest(
        &cfg,
        &cfg.hosts[0],
        Arc::new(Fake(world.clone())),
        rename_stand::via_local_remotes(dir.path(), r, ORIGIN),
    )
    .unwrap();
    let store_path = cfg.store_path();
    let mut store = Store::open(&store_path).unwrap();
    identity::apply(&mut store, &cfg, &NoResolver, UnixMillis::now()).unwrap();
    let tip = |id: i64| rename_stand::main_tip(&store, &key(id));

    let first = rename_stand::bare_with(r, "acme/app.git", "lft_gitea_11");
    rename_stand::bare_with(r, "acme/site.git", "lft_gitea_12");
    // State 1.
    rename_stand::one_round(&hs, &store_path);
    assert_eq!(tip(11).as_deref(), Some(first.as_str()));

    // State 2.
    {
        let mut w = world.lock().unwrap();
        w.repos.insert(11, "acme/app-old".into());
        w.repos.insert(21, "acme/app".into());
        w.listing_fails = true;
    }
    rename_stand::rename(r, "acme/app.git", "acme/app-old.git");
    let later = rename_stand::bare_with(r, "acme/app-old.git", "lft_gitea_11_b");
    let other = rename_stand::bare_with(r, "acme/app.git", "lft_gitea_21");
    let moved = rename_stand::bare_with(r, "acme/site.git", "lft_gitea_12_b");
    rename_stand::make_due(&store_path, &[key(11), key(12)]);
    rename_stand::one_round(&hs, &store_path);
    assert_eq!(tip(12).as_deref(), Some(moved.as_str()), "state 2 fetches");
    assert_eq!(
        tip(11).as_deref(),
        Some(first.as_str()),
        "LEAK: 11 fetched repo 21 from its old name"
    );
    assert!(rename_stand::holds_no(&store, &key(11), &other));
    assert!(store.repo(&key(21)).unwrap().is_none());

    // Recovery at the next listing.
    world.lock().unwrap().listing_fails = false;
    rename_stand::make_due(&store_path, &[key(11)]);
    rename_stand::one_round(&hs, &store_path);
    assert_eq!(tip(11).as_deref(), Some(later.as_str()));
    assert!(rename_stand::holds_no(&store, &key(11), &other));
    assert_eq!(tip(21).as_deref(), Some(other.as_str()));
}

/// R124 B1: an enrolled link (`principal add`, a store row, not in the
/// config) is probed by the real user round (a `Sudo` listing as the
/// account, then `/user` to confirm the id) and gets a user snapshot.
/// The config link (alice, 7) is probed as before; a revoked enrolled link
/// (dave, 9) is not probed.
#[test]
fn r124_enrolled_links_get_user_rounds() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(dir.path());
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    let world = Arc::new(Mutex::new(World {
        users: BTreeMap::from([(7, "alice".into()), (8, "bob".into()), (9, "dave".into())]),
        ..World::default()
    }));
    let hs = HostSync::rest(
        &cfg,
        &cfg.hosts[0],
        Arc::new(Fake(world.clone())),
        lanternfish_scm::gitx::GitOptions::new(dir.path().join("tmp")),
    )
    .unwrap();
    let mut store = Store::open(&cfg.store_path()).unwrap();
    identity::apply(&mut store, &cfg, &NoResolver, UnixMillis::now()).unwrap();
    enrolled_link::enroll(&mut store, &cfg, "bob", HOST, "8");
    enrolled_link::enroll(&mut store, &cfg, "dave", HOST, "9");
    enrolled_link::revoke(&mut store, &cfg, "dave");
    let mut budget = hs.budget().unwrap();
    lanternfish_daemon::engine::perm_round(
        &mut store,
        &hs,
        false,
        true,
        &mut budget,
        &std::sync::atomic::AtomicBool::new(false),
    )
    .unwrap();
    let seen = world.lock().unwrap().sudo_seen.clone();
    assert!(seen.iter().any(|u| u == "alice"), "{seen:?}");
    assert!(
        seen.iter().any(|u| u == "bob"),
        "bob was not probed: {seen:?}"
    );
    assert!(
        !seen.iter().any(|u| u == "dave"),
        "a revoked enrolled link was probed"
    );
    for a in ["7", "8"] {
        let s = enrolled_link::user_snap(&store, HOST, a).expect(a);
        assert!(s.complete, "{a}: {:?}", s.lossy);
    }
    assert!(enrolled_link::user_snap(&store, HOST, "9").is_none());
    assert!(enrolled_link::probed(&store, "bob", HOST));
}
